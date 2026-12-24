//! Headless utility to inspect PDF link destinations and compute link jump targets.
//!
//! This example reuses the production `pdf::links` and `pdf::page_layout` modules
//! (via `#[path]` includes) so the delivery CLI can verify the real navigation
//! logic without starting the GUI.
//!
//! Usage:
//!   link_inspect inspect <pdf> [--page P] [--json]
//!   link_inspect jump <pdf> --page P --link N --viewport WxH [--layout L]
//!                        [--rotation DEG] [--scale S] [--fractional F] [--json]
//!   link_inspect classify <URI> [--json]

#![allow(dead_code)]

#[path = "../src/geometry/mod.rs"]
mod geometry;
#[path = "../src/pdf/page_layout.rs"]
mod page_layout;
#[path = "../src/pdf/links.rs"]
mod links;

use std::env;
use std::path::Path;
use std::process::ExitCode;

use iced::Size;
use mupdf::{DestinationKind, Document};

use geometry::{Rect, Vector};
use links::{LinkAction, LinkView, RejectReason, classify_uri, link_hint, plan_link};
use page_layout::{PageLayout, PageLayoutKind};

enum CliError {
    Usage(String),
    Runtime(String),
}

fn usage() -> &'static str {
    "Usage:
  link_inspect inspect <pdf> [--page P] [--json]
  link_inspect jump <pdf> --page P --link N --viewport WxH [--layout L] [--rotation DEG] [--scale S] [--fractional F] [--json]
  link_inspect classify <URI> [--json]

Indices (page, link) are 0-based, matching the inspect output.
Layouts: single, double, double-title, presentation, overview.
"
}

fn runtime<T>(value: Result<T, mupdf::Error>) -> Result<T, CliError> {
    value.map_err(|e| CliError::Runtime(e.to_string()))
}

fn policy_name(policy: links::UriPolicy) -> &'static str {
    match policy {
        links::UriPolicy::External => "external",
        links::UriPolicy::Unsupported => "unsupported",
        links::UriPolicy::Internal => "internal",
    }
}

fn reason_name(reason: RejectReason) -> &'static str {
    match reason {
        RejectReason::UnsupportedScheme => "unsupported_scheme",
        RejectReason::InvalidDestination => "invalid_destination",
        RejectReason::PageOutOfRange => "page_out_of_range",
        RejectReason::UnsupportedLayout => "unsupported_layout",
    }
}

fn opt_f32(value: Option<f32>) -> serde_json::Value {
    match value {
        Some(v) => serde_json::json!(v),
        None => serde_json::Value::Null,
    }
}

fn kind_json(kind: DestinationKind) -> serde_json::Value {
    match kind {
        DestinationKind::Fit => serde_json::json!({"kind": "Fit"}),
        DestinationKind::FitB => serde_json::json!({"kind": "FitB"}),
        DestinationKind::FitH { top } => serde_json::json!({"kind": "FitH", "top": opt_f32(top)}),
        DestinationKind::FitBH { top } => {
            serde_json::json!({"kind": "FitBH", "top": opt_f32(top)})
        }
        DestinationKind::FitV { left } => {
            serde_json::json!({"kind": "FitV", "left": opt_f32(left)})
        }
        DestinationKind::FitBV { left } => {
            serde_json::json!({"kind": "FitBV", "left": opt_f32(left)})
        }
        DestinationKind::XYZ { left, top, zoom } => serde_json::json!({
            "kind": "XYZ",
            "left": opt_f32(left),
            "top": opt_f32(top),
            "zoom": opt_f32(zoom),
        }),
        DestinationKind::FitR {
            left,
            bottom,
            right,
            top,
        } => serde_json::json!({
            "kind": "FitR",
            "left": left,
            "bottom": bottom,
            "right": right,
            "top": top,
        }),
    }
}

fn kind_summary(kind: DestinationKind) -> String {
    kind_json(kind).to_string()
}

fn open_doc(path: &str) -> Result<Document, CliError> {
    let p = Path::new(path);
    if !p.is_file() {
        return Err(CliError::Runtime(format!("PDF not found: {path}")));
    }
    Document::open(&path).map_err(|e| CliError::Runtime(format!("failed to open {path}: {e}")))
}

fn page_bounds(doc: &Document) -> Result<Vec<Rect<f32>>, CliError> {
    let mut out = Vec::new();
    for page in runtime(doc.pages())? {
        let page = runtime(page)?;
        let bounds = runtime(page.bounds())?;
        out.push(bounds.into());
    }
    Ok(out)
}

fn cmd_inspect(args: &[String]) -> Result<(), CliError> {
    let mut path: Option<String> = None;
    let mut page_filter: Option<usize> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--page" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--page requires a value".into()))?;
                page_filter = Some(
                    value
                        .parse::<usize>()
                        .map_err(|_| CliError::Usage(format!("invalid --page: {value}")))?,
                );
            }
            other if other.starts_with("--") => {
                return Err(CliError::Usage(format!("unknown option: {other}")));
            }
            other => {
                if path.is_some() {
                    return Err(CliError::Usage("unexpected extra argument".into()));
                }
                path = Some(other.to_string());
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| CliError::Usage("inspect requires <pdf>".into()))?;
    let doc = open_doc(&path)?;
    let mut pages_json = Vec::new();
    let mut text = String::new();
    for (page_idx, page) in runtime(doc.pages())?.enumerate() {
        let page = runtime(page)?;
        if page_filter.is_some_and(|wanted| wanted != page_idx) {
            continue;
        }
        let bounds = runtime(page.bounds())?;
        let mut links_json = Vec::new();
        for (link_idx, link) in runtime(page.links())?.enumerate() {
            let policy = classify_uri(&link.uri);
            let hint = link_hint(&link.uri, link.dest);
            let dest_json = match link.dest {
                Some(dest) => {
                    let mut obj = kind_json(dest.kind);
                    if let Some(map) = obj.as_object_mut() {
                        map.insert("page_idx".into(), serde_json::json!(dest.loc.page_number));
                        map.insert(
                            "page_number".into(),
                            serde_json::json!(dest.loc.page_number + 1),
                        );
                    }
                    serde_json::Value::Object(obj.as_object().cloned().unwrap_or_default())
                }
                None => serde_json::Value::Null,
            };
            links_json.push(serde_json::json!({
                "link_idx": link_idx,
                "uri": link.uri,
                "bounds": [link.bounds.x0, link.bounds.y0, link.bounds.x1, link.bounds.y1],
                "policy": policy_name(policy),
                "hint": hint,
                "dest": dest_json,
            }));
            text.push_str(&format!(
                "page {page_idx} link {link_idx}: [{}] {} uri={:?}{}\n",
                policy_name(policy),
                hint,
                link.uri,
                match link.dest {
                    Some(dest) => format!(
                        " dest_page={} kind={}",
                        dest.loc.page_number,
                        kind_summary(dest.kind)
                    ),
                    None => String::new(),
                }
            ));
        }
        pages_json.push(serde_json::json!({
            "page_idx": page_idx,
            "bounds": [bounds.x0, bounds.y0, bounds.x1, bounds.y1],
            "link_count": links_json.len(),
            "links": links_json,
        }));
    }
    if json {
        let out = serde_json::json!({"pdf": path, "pages": pages_json});
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| CliError::Runtime(e.to_string()))?
        );
    } else {
        print!("{text}");
    }
    Ok(())
}

fn parse_layout(value: &str) -> Result<PageLayoutKind, CliError> {
    match value {
        "single" => Ok(PageLayoutKind::SinglePage),
        "double" => Ok(PageLayoutKind::DoublePage),
        "double-title" => Ok(PageLayoutKind::DoublePageTitlePage),
        "presentation" => Ok(PageLayoutKind::Presentation),
        "overview" => Ok(PageLayoutKind::Overview),
        other => Err(CliError::Usage(format!(
            "invalid --layout: {other} (expected single|double|double-title|presentation|overview)"
        ))),
    }
}

fn parse_viewport(value: &str) -> Result<Size<f32>, CliError> {
    let parts: Vec<&str> = value.split(['x', 'X', ',']).collect();
    if parts.len() != 2 {
        return Err(CliError::Usage(format!(
            "invalid --viewport: {value} (expected WxH)"
        )));
    }
    let width = parts[0]
        .parse::<f32>()
        .map_err(|_| CliError::Usage(format!("invalid viewport width: {}", parts[0])))?;
    let height = parts[1]
        .parse::<f32>()
        .map_err(|_| CliError::Usage(format!("invalid viewport height: {}", parts[1])))?;
    Ok(Size::new(width, height))
}

fn cmd_jump(args: &[String]) -> Result<(), CliError> {
    let mut path: Option<String> = None;
    let mut page: Option<usize> = None;
    let mut link_idx: Option<usize> = None;
    let mut viewport: Option<Size<f32>> = None;
    let mut layout_kind = PageLayoutKind::SinglePage;
    let mut rotation: i32 = 0;
    let mut scale: f32 = 1.0;
    let mut fractional: f32 = 1.0;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = |i: &mut usize, name: &str| -> Result<String, CliError> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| CliError::Usage(format!("{name} requires a value")))
        };
        match arg {
            "--json" => json = true,
            "--page" => {
                let v = next(&mut i, "--page")?;
                page = Some(
                    v.parse::<usize>()
                        .map_err(|_| CliError::Usage(format!("invalid --page: {v}")))?,
                );
            }
            "--link" => {
                let v = next(&mut i, "--link")?;
                link_idx = Some(
                    v.parse::<usize>()
                        .map_err(|_| CliError::Usage(format!("invalid --link: {v}")))?,
                );
            }
            "--viewport" => {
                let v = next(&mut i, "--viewport")?;
                viewport = Some(parse_viewport(&v)?);
            }
            "--layout" => {
                let v = next(&mut i, "--layout")?;
                layout_kind = parse_layout(&v)?;
            }
            "--rotation" => {
                let v = next(&mut i, "--rotation")?;
                rotation = v
                    .parse::<i32>()
                    .map_err(|_| CliError::Usage(format!("invalid --rotation: {v}")))?;
                if !matches!(rotation, 0 | 90 | 180 | 270) {
                    return Err(CliError::Usage(format!(
                        "invalid --rotation: {rotation} (expected 0|90|180|270)"
                    )));
                }
            }
            "--scale" => {
                let v = next(&mut i, "--scale")?;
                scale = v
                    .parse::<f32>()
                    .map_err(|_| CliError::Usage(format!("invalid --scale: {v}")))?;
            }
            "--fractional" => {
                let v = next(&mut i, "--fractional")?;
                fractional = v
                    .parse::<f32>()
                    .map_err(|_| CliError::Usage(format!("invalid --fractional: {v}")))?;
            }
            other if other.starts_with("--") => {
                return Err(CliError::Usage(format!("unknown option: {other}")));
            }
            other => {
                if path.is_some() {
                    return Err(CliError::Usage("unexpected extra argument".into()));
                }
                path = Some(other.to_string());
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| CliError::Usage("jump requires <pdf>".into()))?;
    let page_idx =
        page.ok_or_else(|| CliError::Usage("jump requires --page P".into()))?;
    let link_idx =
        link_idx.ok_or_else(|| CliError::Usage("jump requires --link N".into()))?;
    let viewport =
        viewport.ok_or_else(|| CliError::Usage("jump requires --viewport WxH".into()))?;

    let doc = open_doc(&path)?;
    let bounds = page_bounds(&doc)?;
    if page_idx >= bounds.len() {
        return Err(CliError::Usage(format!(
            "page index {page_idx} out of range (document has {} pages)",
            bounds.len()
        )));
    }
    let page = runtime(doc.pages())?
        .nth(page_idx)
        .ok_or_else(|| CliError::Usage(format!("page index {page_idx} out of range")))?
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let link = runtime(page.links())?
        .nth(link_idx)
        .ok_or_else(|| CliError::Usage(format!("link index {link_idx} out of range on page {page_idx}")))?;

    let mut layout = PageLayout::new(layout_kind);
    for _ in 0..(rotation / 90) {
        layout.rotate_page_clockwise(page_idx);
    }
    let view = LinkView {
        page_bounds: &bounds,
        layout: &layout,
        scale,
        fractional_scaling: fractional,
        viewport,
    };
    let action = plan_link(&link.uri, link.dest, &view);

    let result = match action {
        LinkAction::Jump(jump) => serde_json::json!({
            "pdf": path,
            "page_idx": page_idx,
            "link_idx": link_idx,
            "uri": link.uri,
            "action": "jump",
            "target_page": jump.page,
            "translation": [jump.translation.x, jump.translation.y],
            "scale": jump.scale,
            "hint": link_hint(&link.uri, link.dest),
        }),
        LinkAction::External { uri } => serde_json::json!({
            "pdf": path,
            "page_idx": page_idx,
            "link_idx": link_idx,
            "uri": link.uri,
            "action": "external",
            "open_uri": uri,
            "hint": link_hint(&link.uri, link.dest),
        }),
        LinkAction::Rejected { reason, hint } => serde_json::json!({
            "pdf": path,
            "page_idx": page_idx,
            "link_idx": link_idx,
            "uri": link.uri,
            "action": "rejected",
            "reason": reason_name(reason),
            "hint": hint,
        }),
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| CliError::Runtime(e.to_string()))?
        );
    } else {
        println!(
            "action: {}",
            result.get("action").and_then(|v| v.as_str()).unwrap_or("?")
        );
        if let Some(obj) = result.as_object() {
            for (key, value) in obj {
                if matches!(key.as_str(), "pdf" | "page_idx" | "link_idx" | "uri" | "action") {
                    continue;
                }
                println!("{key}: {value}");
            }
        }
    }
    Ok(())
}

fn cmd_classify(args: &[String]) -> Result<(), CliError> {
    let mut uri: Option<String> = None;
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other if other.starts_with("--") => {
                return Err(CliError::Usage(format!("unknown option: {other}")));
            }
            other => {
                if uri.is_some() {
                    return Err(CliError::Usage("unexpected extra argument".into()));
                }
                uri = Some(other.to_string());
            }
        }
    }
    let uri = uri.ok_or_else(|| CliError::Usage("classify requires <URI>".into()))?;
    let policy = classify_uri(&uri);
    let hint = link_hint(&uri, None);
    let result = serde_json::json!({
        "uri": uri.trim(),
        "policy": policy_name(policy),
        "hint": hint,
        "external": matches!(policy, links::UriPolicy::External),
    });
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| CliError::Runtime(e.to_string()))?
        );
    } else {
        println!("policy: {}", policy_name(policy));
        println!("hint: {hint}");
    }
    Ok(())
}

fn run(args: &[String]) -> Result<(), CliError> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print!("{}", usage());
        return Ok(());
    }
    match args[0].as_str() {
        "inspect" => cmd_inspect(&args[1..]),
        "jump" => cmd_jump(&args[1..]),
        "classify" => cmd_classify(&args[1..]),
        other => Err(CliError::Usage(format!("unknown command: {other}"))),
    }
}

fn main() -> ExitCode {
    let _ = Vector::<f32>::zero(); // keep geometry linked in all configurations
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::from(0),
        Err(CliError::Usage(message)) => {
            eprintln!("error: {message}");
            ExitCode::from(2)
        }
        Err(CliError::Runtime(message)) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
    }
}
