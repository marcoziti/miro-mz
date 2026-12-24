//! Pure PDF link resolution: destination math, URI scheme policy and hover hints.
//!
//! This module deliberately has no dependency on iced tasks, the widget state or
//! the system opener. It only depends on `mupdf`'s link types, `serde`, the
//! shared geometry types and `super::page_layout`, so the same file can be
//! compiled both inside the main binary and from `examples/link_inspect.rs`.

use iced::Size;
use mupdf::link::LinkDestination;
use mupdf::DestinationKind;
use serde::{Deserialize, Serialize};

use super::page_layout::{PageLayout, PageLayoutKind, PageRotation};
use crate::geometry::{Rect, Vector};

/// Safe range for scales derived from link destinations (Fit* types and XYZ zoom).
/// A scale carried over from the current view (XYZ without zoom, page-only
/// fallbacks) is never clamped here.
pub const MIN_SCALE: f32 = 0.05;
pub const MAX_SCALE: f32 = 20.0;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkJump {
    /// Target page index (0-based).
    pub page: usize,
    /// Same semantics as `PdfViewer::translation` (document space).
    pub translation: Vector<f64>,
    /// Same semantics as `PdfViewer::scale` (effective = scale * fractional_scaling).
    pub scale: f32,
}

pub struct LinkView<'a> {
    pub page_bounds: &'a [Rect<f32>],
    pub layout: &'a PageLayout,
    pub scale: f32,
    pub fractional_scaling: f32,
    pub viewport: Size<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriPolicy {
    /// http / https / mailto: may be opened by the system handler.
    External,
    /// Any other URI scheme: rejected, no side effect.
    Unsupported,
    /// No URI scheme: resolves through the document's internal destination.
    Internal,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkAction {
    Jump(LinkJump),
    External { uri: String },
    Rejected { reason: RejectReason, hint: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    UnsupportedScheme,
    InvalidDestination,
    PageOutOfRange,
    UnsupportedLayout,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AxisAnchor {
    /// Rotated page coordinate aligned with the start of the viewport axis (0).
    Start(f32),
    /// Rotated page coordinate aligned with the centre of the viewport axis.
    Center(f32),
}

struct DestSpec {
    scale: f32,
    x: AxisAnchor,
    y: AxisAnchor,
}

fn scheme_of(uri: &str) -> Option<String> {
    let colon = uri.find(':')?;
    let before = &uri[..colon];
    if before.is_empty() || before.contains(['/', '?', '#']) {
        return None;
    }
    let mut chars = before.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(before.to_ascii_lowercase())
}

/// Classify a link URI by its scheme. Leading/trailing whitespace is ignored.
pub fn classify_uri(uri: &str) -> UriPolicy {
    let uri = uri.trim();
    match scheme_of(uri) {
        Some(scheme) if matches!(scheme.as_str(), "http" | "https" | "mailto") => {
            UriPolicy::External
        }
        Some(_) => UriPolicy::Unsupported,
        None => UriPolicy::Internal,
    }
}

/// Parse the legacy page-only fallbacks: `#page=N[&...]` or a bare integer `N`
/// (both 1-based). Returns `None` for zero, non-numeric or malformed values.
fn parse_page_number_uri(uri: &str) -> Option<usize> {
    let digits = if let Some(rest) = uri.strip_prefix("#page=") {
        rest.split('&').next().unwrap_or("")
    } else {
        uri
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<usize>().ok().filter(|page| *page >= 1)
}

fn reject_hint(reason: RejectReason) -> &'static str {
    match reason {
        RejectReason::UnsupportedScheme => "Unsupported link scheme",
        RejectReason::InvalidDestination => "Invalid link destination",
        RejectReason::PageOutOfRange => "Link target page out of range",
        RejectReason::UnsupportedLayout => "Links are not followed in overview",
    }
}

/// Hover / status hint mirroring zathura's `Link: page N` / `Link: <uri>`.
pub fn link_hint(uri: &str, dest: Option<LinkDestination>) -> String {
    let uri = uri.trim();
    if !uri.is_empty() && scheme_of(uri).is_some() {
        return format!("Link: {uri}");
    }
    if let Some(dest) = dest {
        return format!("Link: page {}", dest.loc.page_number as u64 + 1);
    }
    if let Some(page) = parse_page_number_uri(uri) {
        return format!("Link: page {page}");
    }
    if uri.is_empty() {
        "Link".to_string()
    } else {
        format!("Link: {uri}")
    }
}

/// Decide what activating a link should do. Pure: no state is mutated and the
/// system opener is never invoked here.
pub fn plan_link(uri: &str, dest: Option<LinkDestination>, view: &LinkView<'_>) -> LinkAction {
    let uri = uri.trim();

    match classify_uri(uri) {
        UriPolicy::External => return LinkAction::External { uri: uri.to_string() },
        UriPolicy::Unsupported => {
            let scheme = scheme_of(uri).unwrap_or_default();
            return LinkAction::Rejected {
                reason: RejectReason::UnsupportedScheme,
                hint: format!("Unsupported link scheme: {scheme}"),
            };
        }
        UriPolicy::Internal => {}
    }

    if view.layout.layout == PageLayoutKind::Overview {
        return LinkAction::Rejected {
            reason: RejectReason::UnsupportedLayout,
            hint: reject_hint(RejectReason::UnsupportedLayout).to_string(),
        };
    }

    let result = if let Some(dest) = dest {
        destination_view(dest, view)
    } else if let Some(page) = parse_page_number_uri(uri) {
        page_jump(page - 1, view)
    } else {
        Err(RejectReason::InvalidDestination)
    };

    match result {
        Ok(jump) => LinkAction::Jump(jump),
        Err(reason) => LinkAction::Rejected {
            hint: reject_hint(reason).to_string(),
            reason,
        },
    }
}

fn validate_view(view: &LinkView<'_>) -> Result<(), RejectReason> {
    if view.page_bounds.is_empty() {
        return Err(RejectReason::PageOutOfRange);
    }
    if !view.scale.is_finite() || view.scale <= 0.0 {
        return Err(RejectReason::InvalidDestination);
    }
    if !view.fractional_scaling.is_finite() || view.fractional_scaling <= 0.0 {
        return Err(RejectReason::InvalidDestination);
    }
    let viewport = view.viewport;
    if !viewport.width.is_finite()
        || !viewport.height.is_finite()
        || viewport.width <= 0.0
        || viewport.height <= 0.0
    {
        return Err(RejectReason::InvalidDestination);
    }
    Ok(())
}

/// Jump to a page without destination coordinates, keeping the current scale
/// (even if it lies outside [MIN_SCALE, MAX_SCALE]).
fn page_jump(page: usize, view: &LinkView<'_>) -> Result<LinkJump, RejectReason> {
    validate_view(view)?;
    if page >= view.page_bounds.len() {
        return Err(RejectReason::PageOutOfRange);
    }
    let translation = view
        .layout
        .translation_for_page(
            view.page_bounds,
            view.scale,
            view.fractional_scaling,
            page,
            view.viewport,
        )
        .map_err(|_| RejectReason::InvalidDestination)?;
    if !translation.x.is_finite() || !translation.y.is_finite() {
        return Err(RejectReason::InvalidDestination);
    }
    Ok(LinkJump {
        page,
        translation,
        scale: view.scale,
    })
}

/// Map optional PDF x/y axis constraints to rotated-page axis coordinates.
/// Matches `PageRotation::pdf_cord_to_rotated_page_coord`.
fn pdf_axis_to_rotated(
    rotation: PageRotation,
    bounds: Rect<f32>,
    pdf_x: Option<f32>,
    pdf_y: Option<f32>,
) -> (Option<f32>, Option<f32>) {
    match rotation {
        PageRotation::Deg0 => (
            pdf_x.map(|x| x - bounds.x0.x),
            pdf_y.map(|y| y - bounds.x0.y),
        ),
        PageRotation::Deg90 => (
            pdf_y.map(|y| bounds.x1.y - y),
            pdf_x.map(|x| x - bounds.x0.x),
        ),
        PageRotation::Deg180 => (
            pdf_x.map(|x| bounds.x1.x - x),
            pdf_y.map(|y| bounds.x1.y - y),
        ),
        PageRotation::Deg270 => (
            pdf_y.map(|y| y - bounds.x0.y),
            pdf_x.map(|x| bounds.x1.x - x),
        ),
    }
}

fn rotate_pdf_rect(
    rotation: PageRotation,
    bounds: Rect<f32>,
    rect: Rect<f32>,
) -> Result<Rect<f32>, RejectReason> {
    let corners = [
        Vector::new(rect.x0.x, rect.x0.y),
        Vector::new(rect.x1.x, rect.x0.y),
        Vector::new(rect.x0.x, rect.x1.y),
        Vector::new(rect.x1.x, rect.x1.y),
    ];
    let mut min = Vector::new(f32::INFINITY, f32::INFINITY);
    let mut max = Vector::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
    for corner in corners {
        let p = rotation.pdf_cord_to_rotated_page_coord(corner, bounds);
        if !p.x.is_finite() || !p.y.is_finite() {
            return Err(RejectReason::InvalidDestination);
        }
        min.x = min.x.min(p.x);
        min.y = min.y.min(p.y);
        max.x = max.x.max(p.x);
        max.y = max.y.max(p.y);
    }
    Ok(Rect::from_points(min, max))
}

fn clamp_anchor(coord: f32, len: f32) -> Result<f32, RejectReason> {
    if !coord.is_finite() || !len.is_finite() || len <= 0.0 {
        return Err(RejectReason::InvalidDestination);
    }
    Ok(coord.clamp(0.0, len))
}

fn derived_scale(scale: f32) -> Result<f32, RejectReason> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(RejectReason::InvalidDestination);
    }
    Ok(scale.clamp(MIN_SCALE, MAX_SCALE))
}

fn axis_anchor(
    rotated_coord: Option<f32>,
    rot_len: f32,
    fallback: AxisAnchor,
) -> Result<AxisAnchor, RejectReason> {
    match rotated_coord {
        Some(coord) => Ok(AxisAnchor::Start(clamp_anchor(coord, rot_len)?)),
        None => Ok(fallback),
    }
}

fn destination_spec(
    dest: LinkDestination,
    view: &LinkView<'_>,
    bounds: Rect<f32>,
    rotation: PageRotation,
    rot_size: Vector<f32>,
) -> Result<DestSpec, RejectReason> {
    let (rot_w, rot_h) = (rot_size.x, rot_size.y);
    if !rot_w.is_finite() || !rot_h.is_finite() || rot_w <= 0.0 || rot_h <= 0.0 {
        return Err(RejectReason::InvalidDestination);
    }
    let vw = view.viewport.width as f64;
    let vh = view.viewport.height as f64;
    let fractional = view.fractional_scaling as f64;
    let center_x = AxisAnchor::Center(rot_w / 2.0);
    let center_y = AxisAnchor::Center(rot_h / 2.0);

    let fit_scale = |eff_scale: f64| -> Result<f32, RejectReason> {
        if !eff_scale.is_finite() || eff_scale <= 0.0 {
            return Err(RejectReason::InvalidDestination);
        }
        derived_scale((eff_scale / fractional) as f32)
    };

    match dest.kind {
        DestinationKind::Fit | DestinationKind::FitB => {
            let eff = (vw / rot_w as f64).min(vh / rot_h as f64);
            Ok(DestSpec {
                scale: fit_scale(eff)?,
                x: center_x,
                y: center_y,
            })
        }
        DestinationKind::FitH { top } | DestinationKind::FitBH { top } => {
            if let Some(top) = top
                && !top.is_finite()
            {
                return Err(RejectReason::InvalidDestination);
            }
            let eff = vw / rot_w as f64;
            let (rx, ry) = pdf_axis_to_rotated(rotation, bounds, None, top);
            Ok(DestSpec {
                scale: fit_scale(eff)?,
                x: axis_anchor(rx, rot_w, center_x)?,
                y: axis_anchor(ry, rot_h, center_y)?,
            })
        }
        DestinationKind::FitV { left } | DestinationKind::FitBV { left } => {
            if let Some(left) = left
                && !left.is_finite()
            {
                return Err(RejectReason::InvalidDestination);
            }
            let eff = vh / rot_h as f64;
            let (rx, ry) = pdf_axis_to_rotated(rotation, bounds, left, None);
            Ok(DestSpec {
                scale: fit_scale(eff)?,
                x: axis_anchor(rx, rot_w, center_x)?,
                y: axis_anchor(ry, rot_h, center_y)?,
            })
        }
        DestinationKind::XYZ { left, top, zoom } => {
            for coord in [left, top].into_iter().flatten() {
                if !coord.is_finite() {
                    return Err(RejectReason::InvalidDestination);
                }
            }
            let scale = match zoom {
                Some(z) if z.is_finite() && z > 0.0 => derived_scale(z / 100.0)?,
                _ => view.scale,
            };
            let (rx, ry) = pdf_axis_to_rotated(rotation, bounds, left, top);
            Ok(DestSpec {
                scale,
                x: axis_anchor(rx, rot_w, center_x)?,
                y: axis_anchor(ry, rot_h, center_y)?,
            })
        }
        DestinationKind::FitR {
            left,
            bottom,
            right,
            top,
        } => {
            if [left, bottom, right, top]
                .into_iter()
                .any(|v| !v.is_finite())
            {
                return Err(RejectReason::InvalidDestination);
            }
            let (x0, x1) = if left <= right {
                (left, right)
            } else {
                (right, left)
            };
            let (y0, y1) = if bottom <= top {
                (bottom, top)
            } else {
                (top, bottom)
            };
            if x1 <= x0 || y1 <= y0 {
                return Err(RejectReason::InvalidDestination);
            }
            let pdf_rect = Rect::from_points(Vector::new(x0, y0), Vector::new(x1, y1));
            let rotated = rotate_pdf_rect(rotation, bounds, pdf_rect)?;
            let (rr_w, rr_h) = (rotated.width(), rotated.height());
            if !rr_w.is_finite() || !rr_h.is_finite() || rr_w <= 0.0 || rr_h <= 0.0 {
                return Err(RejectReason::InvalidDestination);
            }
            let eff = (vw / rr_w as f64).min(vh / rr_h as f64);
            let scale = fit_scale(eff)?;
            let center = rotated.center();
            Ok(DestSpec {
                scale,
                x: AxisAnchor::Center(clamp_anchor(center.x, rot_w)?),
                y: AxisAnchor::Center(clamp_anchor(center.y, rot_h)?),
            })
        }
    }
}

fn destination_view(dest: LinkDestination, view: &LinkView<'_>) -> Result<LinkJump, RejectReason> {
    validate_view(view)?;
    let page = dest.loc.page_number as usize;
    if page >= view.page_bounds.len() {
        return Err(RejectReason::PageOutOfRange);
    }
    let bounds = view.page_bounds[page];
    let rotation = view.layout.rotation(page);
    let rot_size = rotation.rotated_size(bounds.size());
    let spec = destination_spec(dest, view, bounds, rotation, rot_size)?;

    if view.layout.layout == PageLayoutKind::Presentation {
        // Presentation snaps the closest page to the viewport centre, so only
        // the target page and scale are preserved.
        let translation = view
            .layout
            .translation_for_page(
                view.page_bounds,
                spec.scale,
                view.fractional_scaling,
                page,
                view.viewport,
            )
            .map_err(|_| RejectReason::InvalidDestination)?;
        if !translation.x.is_finite() || !translation.y.is_finite() {
            return Err(RejectReason::InvalidDestination);
        }
        return Ok(LinkJump {
            page,
            translation,
            scale: spec.scale,
        });
    }

    let eff = spec.scale as f64 * view.fractional_scaling as f64;
    if !eff.is_finite() || eff <= 0.0 {
        return Err(RejectReason::InvalidDestination);
    }
    let rects = view
        .layout
        .pages_rects_f64(
            view.page_bounds,
            Vector::new(0.0_f64, 0.0_f64),
            spec.scale,
            view.fractional_scaling,
            view.viewport,
        )
        .map_err(|_| RejectReason::InvalidDestination)?;
    let rect = rects.get(page).ok_or(RejectReason::PageOutOfRange)?;

    let (rot_w, rot_h) = (rot_size.x as f64, rot_size.y as f64);
    let (ax, target_x) = match spec.x {
        AxisAnchor::Start(c) => (c as f64, 0.0),
        AxisAnchor::Center(c) => (c as f64, view.viewport.width as f64 / 2.0),
    };
    let (ay, target_y) = match spec.y {
        AxisAnchor::Start(c) => (c as f64, 0.0),
        AxisAnchor::Center(c) => (c as f64, view.viewport.height as f64 / 2.0),
    };
    let p0_x = rect.x0.x + (ax / rot_w) * rect.width();
    let p0_y = rect.x0.y + (ay / rot_h) * rect.height();
    let tx = (p0_x - target_x) / eff;
    let ty = (p0_y - target_y) / eff;
    if !tx.is_finite() || !ty.is_finite() {
        return Err(RejectReason::InvalidDestination);
    }

    Ok(LinkJump {
        page,
        translation: Vector::new(tx, ty),
        scale: spec.scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mupdf::DestinationKind;
    use mupdf::document::Location;
    use mupdf::link::LinkDestination;

    fn bounds(w: f32, h: f32) -> Rect<f32> {
        Rect::from_pos_size(Vector::new(0.0, 0.0), Vector::new(w, h))
    }

    fn dest(page_number: u32, kind: DestinationKind) -> Option<LinkDestination> {
        Some(LinkDestination {
            loc: Location {
                chapter: 0,
                page_in_chapter: page_number,
                page_number,
            },
            kind,
        })
    }

    fn layout(kind: PageLayoutKind) -> PageLayout {
        PageLayout::new(kind)
    }

    fn rotated(kind: PageLayoutKind, page: usize, steps: usize) -> PageLayout {
        let mut l = PageLayout::new(kind);
        for _ in 0..steps {
            l.rotate_page_clockwise(page);
        }
        l
    }

    fn make_view<'a>(
        page_bounds: &'a [Rect<f32>],
        layout: &'a PageLayout,
        scale: f32,
        viewport: Size<f32>,
    ) -> LinkView<'a> {
        LinkView {
            page_bounds,
            layout,
            scale,
            fractional_scaling: 1.0,
            viewport,
        }
    }

    fn approx(actual: f64, expected: f64, label: &str) {
        assert!(
            (actual - expected).abs() < 1e-3,
            "{label}: expected {expected}, got {actual}"
        );
    }

    fn approx_f32(actual: f32, expected: f32, label: &str) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "{label}: expected {expected}, got {actual}"
        );
    }

    fn expect_jump(
        action: LinkAction,
        page: usize,
        scale: f32,
        tx: f64,
        ty: f64,
        label: &str,
    ) {
        match action {
            LinkAction::Jump(jump) => {
                assert_eq!(jump.page, page, "{label}: page");
                approx_f32(jump.scale, scale, label);
                approx(jump.translation.x, tx, &format!("{label}: tx"));
                approx(jump.translation.y, ty, &format!("{label}: ty"));
            }
            other => panic!("{label}: expected jump, got {other:?}"),
        }
    }

    fn expect_rejected(action: LinkAction, reason: RejectReason, hint: &str, label: &str) {
        match action {
            LinkAction::Rejected {
                reason: got,
                hint: got_hint,
            } => {
                assert_eq!(got, reason, "{label}: reason");
                assert_eq!(got_hint, hint, "{label}: hint");
            }
            other => panic!("{label}: expected rejected, got {other:?}"),
        }
    }

    #[test]
    fn classify_uri_allows_only_http_https_mailto() {
        for uri in [
            "http://example.com",
            "https://example.com/path?q=1",
            "mailto:user@example.com?subject=Hi",
            "HTTP://EXAMPLE.COM",
            "  https://example.com  ",
        ] {
            assert_eq!(classify_uri(uri), UriPolicy::External, "{uri}");
        }
        for uri in [
            "file:///etc/passwd",
            "ftp://example.com/a",
            "javascript:alert(1)",
            "data:text/plain,hello",
            "tel:+1234",
        ] {
            assert_eq!(classify_uri(uri), UriPolicy::Unsupported, "{uri}");
        }
        for uri in [
            "#page=2",
            "#nameddest=section-text",
            "2",
            "",
            "www.example.com",
            "/path:with:colon",
            "foo/bar:baz",
            "#nameddest=foo:bar",
        ] {
            assert_eq!(classify_uri(uri), UriPolicy::Internal, "{uri}");
        }
    }

    #[test]
    fn link_hint_formats_internal_and_external_links() {
        assert_eq!(link_hint("https://example.com", None), "Link: https://example.com");
        assert_eq!(link_hint("file:///etc/passwd", None), "Link: file:///etc/passwd");
        assert_eq!(link_hint("#page=2", None), "Link: page 2");
        assert_eq!(link_hint("2", None), "Link: page 2");
        assert_eq!(link_hint("#page=3&zoom=100", None), "Link: page 3");
        assert_eq!(link_hint("", None), "Link");
        assert_eq!(link_hint("   ", None), "Link");
        assert_eq!(
            link_hint("  https://example.com  ", None),
            "Link: https://example.com"
        );
        assert_eq!(
            link_hint("#nameddest=unknown", None),
            "Link: #nameddest=unknown"
        );
        assert_eq!(
            link_hint("", dest(1, DestinationKind::XYZ { left: None, top: None, zoom: None })),
            "Link: page 2"
        );
    }

    #[test]
    fn plan_link_external_and_unsupported_schemes() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));

        assert_eq!(
            plan_link("https://example.com", None, &view),
            LinkAction::External {
                uri: "https://example.com".to_string()
            }
        );
        assert_eq!(
            plan_link("  https://example.com  ", None, &view),
            LinkAction::External {
                uri: "https://example.com".to_string()
            }
        );
        expect_rejected(
            plan_link("file:///etc/passwd", None, &view),
            RejectReason::UnsupportedScheme,
            "Unsupported link scheme: file",
            "file scheme",
        );
        expect_rejected(
            plan_link("javascript:alert(1)", None, &view),
            RejectReason::UnsupportedScheme,
            "Unsupported link scheme: javascript",
            "javascript scheme",
        );
        expect_rejected(
            plan_link("#nameddest=unknown", None, &view),
            RejectReason::InvalidDestination,
            "Invalid link destination",
            "unresolved named dest",
        );
        expect_rejected(
            plan_link("", None, &view),
            RejectReason::InvalidDestination,
            "Invalid link destination",
            "empty uri",
        );
    }

    #[test]
    fn xyz_destination_aligns_point_with_viewport_top_left() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));

        let d = dest(
            0,
            DestinationKind::XYZ {
                left: Some(100.0),
                top: Some(200.0),
                zoom: None,
            },
        );
        expect_jump(
            plan_link("", d, &view),
            0,
            1.0,
            200.0,
            100.0,
            "XYZ both",
        );
    }

    #[test]
    fn xyz_missing_axes_centre_the_page() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));

        let top_only = dest(
            0,
            DestinationKind::XYZ {
                left: None,
                top: Some(200.0),
                zoom: None,
            },
        );
        expect_jump(
            plan_link("", top_only, &view),
            0,
            1.0,
            0.0,
            100.0,
            "XYZ top only",
        );

        let left_only = dest(
            0,
            DestinationKind::XYZ {
                left: Some(100.0),
                top: None,
                zoom: None,
            },
        );
        expect_jump(
            plan_link("", left_only, &view),
            0,
            1.0,
            200.0,
            0.0,
            "XYZ left only",
        );

        let neither = dest(
            0,
            DestinationKind::XYZ {
                left: None,
                top: None,
                zoom: None,
            },
        );
        expect_jump(
            plan_link("", neither, &view),
            0,
            1.0,
            0.0,
            0.0,
            "XYZ neither",
        );
    }

    #[test]
    fn xyz_zoom_applies_only_when_positive() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));
        let make = |zoom: Option<f32>| {
            dest(
                0,
                DestinationKind::XYZ {
                    left: Some(100.0),
                    top: Some(200.0),
                    zoom,
                },
            )
        };

        expect_jump(
            plan_link("", make(Some(150.0)), &view),
            0,
            1.5,
            66.6667,
            0.0,
            "XYZ zoom 150",
        );
        for zoom in [Some(100.0), Some(0.0), Some(-5.0), Some(f32::NAN), None] {
            expect_jump(
                plan_link("", make(zoom), &view),
                0,
                1.0,
                200.0,
                100.0,
                &format!("XYZ zoom {zoom:?} ignored"),
            );
        }
    }

    #[test]
    fn current_scale_outside_safe_range_is_preserved_when_zoom_not_requested() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let none = dest(
            0,
            DestinationKind::XYZ {
                left: None,
                top: None,
                zoom: None,
            },
        );

        let view_high = make_view(&bounds, &layout, 30.0, Size::new(800.0, 600.0));
        expect_jump(
            plan_link("", none, &view_high),
            0,
            30.0,
            0.0,
            0.0,
            "scale 30 preserved",
        );

        let view_low = make_view(&bounds, &layout, 0.02, Size::new(800.0, 600.0));
        expect_jump(
            plan_link("", none, &view_low),
            0,
            0.02,
            0.0,
            0.0,
            "scale 0.02 preserved",
        );
    }

    #[test]
    fn fit_destinations_compute_expected_scale_and_anchor() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));

        for kind in [DestinationKind::Fit, DestinationKind::FitB] {
            expect_jump(
                plan_link("", dest(0, kind), &view),
                0,
                0.75,
                0.0,
                0.0,
                "Fit",
            );
        }

        for kind in [
            DestinationKind::FitH { top: Some(300.0) },
            DestinationKind::FitBH { top: Some(300.0) },
        ] {
            expect_jump(
                plan_link("", dest(0, kind), &view),
                0,
                1.3333334,
                0.0,
                125.0,
                "FitH top",
            );
        }
        for kind in [
            DestinationKind::FitH { top: None },
            DestinationKind::FitBH { top: None },
        ] {
            expect_jump(
                plan_link("", dest(0, kind), &view),
                0,
                1.3333334,
                0.0,
                0.0,
                "FitH none",
            );
        }

        for kind in [
            DestinationKind::FitV { left: Some(100.0) },
            DestinationKind::FitBV { left: Some(100.0) },
        ] {
            expect_jump(
                plan_link("", dest(0, kind), &view),
                0,
                0.75,
                333.3333,
                0.0,
                "FitV left",
            );
        }
        for kind in [
            DestinationKind::FitV { left: None },
            DestinationKind::FitBV { left: None },
        ] {
            expect_jump(
                plan_link("", dest(0, kind), &view),
                0,
                0.75,
                0.0,
                0.0,
                "FitV none",
            );
        }
    }

    #[test]
    fn fitr_fits_and_centres_rect_and_rejects_invalid() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));

        let valid = dest(
            0,
            DestinationKind::FitR {
                left: 50.0,
                bottom: 100.0,
                right: 350.0,
                top: 300.0,
            },
        );
        expect_jump(
            plan_link("", valid, &view),
            0,
            2.6666667,
            -100.0,
            -200.0,
            "FitR valid",
        );

        // Reversed corners are normalised to the same rectangle.
        let reversed = dest(
            0,
            DestinationKind::FitR {
                left: 350.0,
                bottom: 300.0,
                right: 50.0,
                top: 100.0,
            },
        );
        expect_jump(
            plan_link("", reversed, &view),
            0,
            2.6666667,
            -100.0,
            -200.0,
            "FitR reversed",
        );

        for (kind, label) in [
            (
                DestinationKind::FitR {
                    left: 50.0,
                    bottom: 100.0,
                    right: 50.0,
                    top: 300.0,
                },
                "zero width",
            ),
            (
                DestinationKind::FitR {
                    left: 50.0,
                    bottom: 100.0,
                    right: 350.0,
                    top: 100.0,
                },
                "zero height",
            ),
            (
                DestinationKind::FitR {
                    left: f32::NAN,
                    bottom: 100.0,
                    right: 350.0,
                    top: 300.0,
                },
                "nan",
            ),
        ] {
            expect_rejected(
                plan_link("", dest(0, kind), &view),
                RejectReason::InvalidDestination,
                "Invalid link destination",
                label,
            );
        }
    }

    #[test]
    fn rotation_maps_pdf_axes_to_rotated_axes() {
        let bounds = [bounds(600.0, 800.0)];
        let viewport = Size::new(800.0, 600.0);

        // 90 degrees clockwise: rotated page is 800x600.
        let l90 = rotated(PageLayoutKind::SinglePage, 0, 1);
        let v90 = make_view(&bounds, &l90, 1.0, viewport);
        expect_jump(
            plan_link(
                "",
                dest(
                    0,
                    DestinationKind::XYZ {
                        left: None,
                        top: Some(200.0),
                        zoom: None,
                    },
                ),
                &v90,
            ),
            0,
            1.0,
            600.0,
            0.0,
            "Deg90 top",
        );
        expect_jump(
            plan_link(
                "",
                dest(
                    0,
                    DestinationKind::XYZ {
                        left: Some(100.0),
                        top: None,
                        zoom: None,
                    },
                ),
                &v90,
            ),
            0,
            1.0,
            0.0,
            100.0,
            "Deg90 left",
        );
        expect_jump(
            plan_link(
                "",
                dest(0, DestinationKind::FitH { top: Some(300.0) }),
                &v90,
            ),
            0,
            1.0,
            500.0,
            0.0,
            "Deg90 FitH",
        );
        expect_jump(
            plan_link(
                "",
                dest(
                    0,
                    DestinationKind::FitR {
                        left: 50.0,
                        bottom: 100.0,
                        right: 350.0,
                        top: 300.0,
                    },
                ),
                &v90,
            ),
            0,
            2.0,
            200.0,
            -100.0,
            "Deg90 FitR",
        );

        // 180 degrees: rotated page stays 600x800.
        let l180 = rotated(PageLayoutKind::SinglePage, 0, 2);
        let v180 = make_view(&bounds, &l180, 1.0, viewport);
        expect_jump(
            plan_link(
                "",
                dest(
                    0,
                    DestinationKind::XYZ {
                        left: Some(100.0),
                        top: Some(200.0),
                        zoom: None,
                    },
                ),
                &v180,
            ),
            0,
            1.0,
            600.0,
            500.0,
            "Deg180 XYZ",
        );

        // 270 degrees: rotated page is 800x600.
        let l270 = rotated(PageLayoutKind::SinglePage, 0, 3);
        let v270 = make_view(&bounds, &l270, 1.0, viewport);
        expect_jump(
            plan_link(
                "",
                dest(
                    0,
                    DestinationKind::XYZ {
                        left: Some(100.0),
                        top: Some(200.0),
                        zoom: None,
                    },
                ),
                &v270,
            ),
            0,
            1.0,
            200.0,
            500.0,
            "Deg270 XYZ",
        );
    }

    #[test]
    fn double_page_layouts_use_spread_geometry() {
        let bounds = [bounds(600.0, 800.0), bounds(600.0, 800.0), bounds(600.0, 800.0)];
        let viewport = Size::new(800.0, 600.0);

        let double = layout(PageLayoutKind::DoublePage);
        let v = make_view(&bounds, &double, 1.0, viewport);
        expect_jump(
            plan_link(
                "",
                dest(
                    1,
                    DestinationKind::XYZ {
                        left: Some(0.0),
                        top: Some(0.0),
                        zoom: None,
                    },
                ),
                &v,
            ),
            1,
            1.0,
            405.0,
            -100.0,
            "DoublePage page 1",
        );

        let title = layout(PageLayoutKind::DoublePageTitlePage);
        let v = make_view(&bounds, &title, 1.0, viewport);
        expect_jump(
            plan_link(
                "",
                dest(
                    2,
                    DestinationKind::XYZ {
                        left: Some(0.0),
                        top: Some(0.0),
                        zoom: None,
                    },
                ),
                &v,
            ),
            2,
            1.0,
            405.0,
            710.0,
            "DoublePageTitlePage page 2",
        );
    }

    #[test]
    fn presentation_centres_target_page() {
        let bounds = [bounds(600.0, 800.0), bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::Presentation);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));
        expect_jump(
            plan_link(
                "",
                dest(
                    1,
                    DestinationKind::XYZ {
                        left: Some(100.0),
                        top: Some(200.0),
                        zoom: None,
                    },
                ),
                &view,
            ),
            1,
            1.0,
            0.0,
            810.0,
            "Presentation page 1",
        );
    }

    #[test]
    fn overview_rejects_link_following() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::Overview);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));
        expect_rejected(
            plan_link(
                "",
                dest(
                    0,
                    DestinationKind::XYZ {
                        left: Some(100.0),
                        top: Some(200.0),
                        zoom: None,
                    },
                ),
                &view,
            ),
            RejectReason::UnsupportedLayout,
            "Links are not followed in overview",
            "overview dest",
        );
        expect_rejected(
            plan_link("#page=2", None, &view),
            RejectReason::UnsupportedLayout,
            "Links are not followed in overview",
            "overview page fallback",
        );
    }

    #[test]
    fn scale_and_anchor_clamping() {
        let bounds = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&bounds, &layout, 1.0, Size::new(800.0, 600.0));

        let huge = dest(
            0,
            DestinationKind::XYZ {
                left: None,
                top: None,
                zoom: Some(1e9),
            },
        );
        match plan_link("", huge, &view) {
            LinkAction::Jump(jump) => approx_f32(jump.scale, MAX_SCALE, "zoom clamp high"),
            other => panic!("expected jump, got {other:?}"),
        }
        let tiny = dest(
            0,
            DestinationKind::XYZ {
                left: None,
                top: None,
                zoom: Some(0.001),
            },
        );
        match plan_link("", tiny, &view) {
            LinkAction::Jump(jump) => approx_f32(jump.scale, MIN_SCALE, "zoom clamp low"),
            other => panic!("expected jump, got {other:?}"),
        }

        let big_view = make_view(&bounds, &layout, 1.0, Size::new(40000.0, 40000.0));
        match plan_link("", dest(0, DestinationKind::Fit), &big_view) {
            LinkAction::Jump(jump) => approx_f32(jump.scale, MAX_SCALE, "fit clamp"),
            other => panic!("expected jump, got {other:?}"),
        }

        let out_of_page = dest(
            0,
            DestinationKind::XYZ {
                left: Some(-50.0),
                top: Some(99999.0),
                zoom: None,
            },
        );
        expect_jump(
            plan_link("", out_of_page, &view),
            0,
            1.0,
            100.0,
            700.0,
            "coordinate clamp",
        );
    }

    #[test]
    fn invalid_pages_and_view_inputs_are_rejected() {
        let one = [bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&one, &layout, 1.0, Size::new(800.0, 600.0));
        let xyz = |page| {
            dest(
                page,
                DestinationKind::XYZ {
                    left: Some(10.0),
                    top: Some(20.0),
                    zoom: None,
                },
            )
        };

        expect_rejected(
            plan_link("", xyz(1), &view),
            RejectReason::PageOutOfRange,
            "Link target page out of range",
            "page == len",
        );
        expect_rejected(
            plan_link("", xyz(u32::MAX), &view),
            RejectReason::PageOutOfRange,
            "Link target page out of range",
            "page u32::MAX",
        );

        let empty: [Rect<f32>; 0] = [];
        let empty_view = make_view(&empty, &layout, 1.0, Size::new(800.0, 600.0));
        expect_rejected(
            plan_link("", xyz(0), &empty_view),
            RejectReason::PageOutOfRange,
            "Link target page out of range",
            "empty bounds",
        );

        for kind in [
            DestinationKind::XYZ {
                left: Some(f32::NAN),
                top: None,
                zoom: None,
            },
            DestinationKind::XYZ {
                left: None,
                top: Some(f32::INFINITY),
                zoom: None,
            },
            DestinationKind::FitH {
                top: Some(f32::NAN),
            },
            DestinationKind::FitV {
                left: Some(f32::NEG_INFINITY),
            },
        ] {
            expect_rejected(
                plan_link("", dest(0, kind), &view),
                RejectReason::InvalidDestination,
                "Invalid link destination",
                "non-finite coordinate",
            );
        }

        let zero_viewport = make_view(&one, &layout, 1.0, Size::new(0.0, 0.0));
        expect_rejected(
            plan_link("", xyz(0), &zero_viewport),
            RejectReason::InvalidDestination,
            "Invalid link destination",
            "zero viewport",
        );

        let mut bad_view = make_view(&one, &layout, 1.0, Size::new(800.0, 600.0));
        bad_view.fractional_scaling = 0.0;
        expect_rejected(
            plan_link("", xyz(0), &bad_view),
            RejectReason::InvalidDestination,
            "Invalid link destination",
            "zero fractional scaling",
        );
        bad_view.fractional_scaling = f32::NAN;
        expect_rejected(
            plan_link("", xyz(0), &bad_view),
            RejectReason::InvalidDestination,
            "Invalid link destination",
            "nan fractional scaling",
        );

        let bad_scale_view = make_view(&one, &layout, 0.0, Size::new(800.0, 600.0));
        expect_rejected(
            plan_link("", xyz(0), &bad_scale_view),
            RejectReason::InvalidDestination,
            "Invalid link destination",
            "zero current scale",
        );
    }

    #[test]
    fn page_fragment_fallbacks_keep_current_scale() {
        let two = [bounds(600.0, 800.0), bounds(600.0, 800.0)];
        let layout = layout(PageLayoutKind::SinglePage);
        let view = make_view(&two, &layout, 1.0, Size::new(800.0, 600.0));

        // Second page rect at translation=0 is y=710..1510 (page 0 centered, +GAP 10,
        // + half heights 800), so centring it needs translation y = 1110 - 300 = 810.
        expect_jump(
            plan_link("#page=2", None, &view),
            1,
            1.0,
            0.0,
            810.0,
            "#page=2",
        );
        expect_jump(
            plan_link("  #page=2&zoom=150  ", None, &view),
            1,
            1.0,
            0.0,
            810.0,
            "#page=2&zoom",
        );
        expect_jump(
            plan_link("2", None, &view),
            1,
            1.0,
            0.0,
            810.0,
            "bare number",
        );

        let high_scale = make_view(&two, &layout, 30.0, Size::new(800.0, 600.0));
        match plan_link("#page=2", None, &high_scale) {
            LinkAction::Jump(jump) => {
                assert_eq!(jump.page, 1);
                approx_f32(jump.scale, 30.0, "page fallback keeps scale");
                // Translation is in document space, independent of the scale factor.
                approx(jump.translation.y, 810.0, "page fallback translation");
            }
            other => panic!("expected jump, got {other:?}"),
        }

        for uri in ["#page=0", "#page=abc", "#page=", "#nameddest=missing"] {
            expect_rejected(
                plan_link(uri, None, &view),
                RejectReason::InvalidDestination,
                "Invalid link destination",
                uri,
            );
        }
        expect_rejected(
            plan_link("#page=3", None, &view),
            RejectReason::PageOutOfRange,
            "Link target page out of range",
            "#page=3",
        );
    }
}
