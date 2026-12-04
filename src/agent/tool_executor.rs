// Comprehensive tool executor for all 35+ video editing tools
// Maps tool names to actual video processing function calls

use crate::AppState;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

/// HyperFrames needs the runtime libraries present in the document. The model
/// authors the scene, but the envelope owns the plumbing — including GSAP,
/// Three.js and a seek-safe deterministic clock. Without these, the CLI check
/// fails with `missing_gsap_script` / `missing_three_script`.
const HF_GSAP_CDN: &str = "https://cdn.jsdelivr.net/npm/gsap@3.14.2/dist/gsap.min.js";
const HF_THREE_CDN: &str = "https://cdn.jsdelivr.net/npm/three@0.147.0/build/three.min.js";

/// Deterministic browser shim injected before the model's script:
/// - `Math.random()` → an index-seeded LCG (`__hfRand`)
/// - `performance.now()` / `Date.now()` → timeline time (`__hfNowMs`)
/// - `requestAnimationFrame` / `setAnimationLoop` → a seek-driven callback queue
///   (`__hfRaf`) so Three.js renders exactly the requested frame, not wall clock.
/// This is framework plumbing only; it makes no visual decisions.
fn hf_runtime_shim() -> &'static str {
    r#"<script>
window.__hfNowValue=window.__hfNowValue||0;
window.__hfRand=window.__hfRand||(function(){var s=1337;return function(){s=(s*1664525+1013904223)>>>0;return s/4294967296;};})();
window.__hfNowMs=function(){return (window.__hfNowValue||0)*1000;};
window.__hfRafQueue=window.__hfRafQueue||[];
window.__hfRaf=function(cb){if(typeof cb==='function'&&window.__hfRafQueue.indexOf(cb)===-1){window.__hfRafQueue.push(cb);}};
window.__hfSeekRender=function(t){window.__hfNowValue=t||0;window.__hfRafQueue.slice().forEach(function(cb){try{cb(window.__hfNowValue);}catch(e){}});};
window.addEventListener('hf-seek',function(e){window.__hfSeekRender((e.detail&&e.detail.time)||0);});
</script>"#
}

/// Rewrite non-deterministic constructs inside one inline script. HyperFrames
/// lints these as errors because a wall-clock render differs from a seek.
fn hf_sanitize_script_body(js: &str) -> String {
    let mut out = js.to_string();
    out = out.replace("Math.random", "__hfRand");
    out = out.replace("performance.now", "__hfNowMs");
    out = out.replace("Date.now", "__hfNowMs");
    out = out.replace("requestAnimationFrame", "__hfRaf");
    // renderer.setAnimationLoop(cb) is a wall-clock loop; route it through the
    // same seek-driven callback registry.
    if let Ok(re) = regex::Regex::new(r"\b[A-Za-z_$][A-Za-z0-9_$]*\.setAnimationLoop\s*\(") {
        out = re.replace_all(&out, "__hfRaf(").to_string();
    }
    // Animating letterSpacing triggers layout/reflow and is rejected by lint.
    // Removing the tween property keeps the entrance motion seek-safe; the
    // element's static CSS letter-spacing still applies.
    if let Ok(re) = regex::Regex::new(r#"(?i)letterSpacing\s*:\s*("[^"]*"|'[^']*'|[^,}\n]+)\s*,?"#)
    {
        out = re.replace_all(&out, "").to_string();
    }
    // Infinite repeats never settle inside a finite composition window.
    if let Ok(re) = regex::Regex::new(r"(?i)repeat\s*:\s*-1") {
        out = re.replace_all(&out, "repeat: 0").to_string();
    }
    out
}

/// Apply the deterministic rewrite to every inline <script> block while
/// leaving external/CDN scripts untouched.
fn hf_deterministic_scripts(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find("<script") else {
            out.push_str(rest);
            break;
        };
        let Some(open_end_rel) = rest[start..].find('>') else {
            out.push_str(rest);
            break;
        };
        let open_end = start + open_end_rel + 1;
        out.push_str(&rest[..open_end]);
        let open_tag = &rest[start..open_end];
        let inner_lower = rest[open_end..].to_ascii_lowercase();
        let Some(close_rel) = inner_lower.find("</script>") else {
            out.push_str(&rest[open_end..]);
            break;
        };
        let close = open_end + close_rel;
        let inner = &rest[open_end..close];
        if open_tag.to_ascii_lowercase().contains("src=") {
            out.push_str(inner);
        } else {
            out.push_str(&hf_sanitize_script_body(inner));
        }
        rest = &rest[close..];
    }
    out
}

/// Owner policy: no media may live in a data URI. Models frequently add a
/// 3%-opacity SVG grain/noise texture as a CSS `url("data:...")`. Strip those
/// declarations before the landing-page gate so the gate judges the real
/// product image instead of rejecting an otherwise valid composition.
fn hf_strip_data_uri_css(html: &str) -> String {
    if !html.to_ascii_lowercase().contains("data:") {
        return html.to_string();
    }
    let Ok(re) =
        regex::Regex::new(r#"(?i)url\(\s*(?:"data:[^"]*"|'data:[^']*'|data:[^)\s]*)\s*\)"#)
    else {
        return html.to_string();
    };
    re.replace_all(html, "none").to_string()
}

/// Standalone-HTML safety net: if the model references `var(--bg)`/`var(--fg)`
/// but never defines them, inject readable defaults. Composition authoring gets
/// the richer palette-derived variables from `assemble_composition`.
fn hf_default_css_vars(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let uses_bg = lower.contains("var(--bg)") || lower.contains("var(--background)");
    let uses_fg = lower.contains("var(--fg)") || lower.contains("var(--text)");
    let has_bg = lower.contains("--bg:") || lower.contains("--background:");
    let has_fg = lower.contains("--fg:") || lower.contains("--text:");
    if (!uses_bg || has_bg) && (!uses_fg || has_fg) {
        return html.to_string();
    }
    let mut vars = String::new();
    if uses_bg && !has_bg {
        vars.push_str("--bg:#0B0B0F;--background:#0B0B0F;");
    }
    if uses_fg && !has_fg {
        vars.push_str("--fg:#F7F7F5;--text:#F7F7F5;");
    }
    if vars.is_empty() {
        return html.to_string();
    }
    let style = format!("<style>:root{{{vars}}}</style>");
    let mut out = html.to_string();
    if let Some(pos) = out.to_ascii_lowercase().find("<head") {
        if let Some(end) = out[pos..].find('>') {
            out.insert_str(pos + end + 1, &style);
        }
    } else {
        out.insert_str(0, &style);
    }
    out
}

/// Markup with comment/style/inline-script **bodies** removed, keeping the
/// tags. A model that writes `<script src="...gsap...">` inside an inline
/// script (or a FIX comment) used to fool the "already loaded" regex while the
/// CLI parser correctly saw no external script, so the runtime was never
/// injected and every render failed `missing_gsap_script`.
fn hf_script_markup(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let lower = rest[start..].to_ascii_lowercase();
        if lower.starts_with("<!--") {
            let Some(end) = rest[start..].find("-->") else {
                break;
            };
            rest = &rest[start + end + 3..];
            continue;
        }
        if lower.starts_with("<script") || lower.starts_with("<style") {
            let is_script = lower.starts_with("<script");
            let close_tag = if is_script { "</script>" } else { "</style>" };
            let Some(open_end_rel) = rest[start..].find('>') else {
                break;
            };
            let open_end = start + open_end_rel + 1;
            out.push_str(&rest[start..open_end]);
            let inner = rest[open_end..].to_ascii_lowercase();
            let Some(close_rel) = inner.find(close_tag) else {
                break;
            };
            let close = open_end + close_rel;
            out.push_str(&rest[close..close + close_tag.len()]);
            rest = &rest[close + close_tag.len()..];
            continue;
        }
        let Some(end_rel) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            break;
        };
        out.push_str(&rest[start..start + end_rel + 1]);
        rest = &rest[start + end_rel + 1..];
    }
    out.push_str(rest);
    out
}

/// Ensure the runtime libraries and deterministic shim exist in the document.
/// Idempotent: a real model-authored CDN tag is respected rather than
/// duplicated.
fn hf_ensure_runtime_scripts(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut inject = String::new();
    let uses_gsap = lower.contains("gsap") || lower.contains("__timelines");
    let uses_three = lower.contains("three.")
        || lower.contains("three/")
        || lower.contains("webglrenderer")
        || lower.contains("three.min.js");
    // Scan real markup only: comments and inline script/style bodies are not
    // evidence that an external library is loaded.
    let markup = hf_script_markup(html);
    let has_gsap_script = regex::Regex::new(r#"(?i)<script[^>]+src=["'][^"']*gsap[^"']*["']"#)
        .map(|re| re.is_match(&markup))
        .unwrap_or(false);
    let has_three_script = regex::Regex::new(r#"(?i)<script[^>]+src=["'][^"']*three[^"']*["']"#)
        .map(|re| re.is_match(&markup))
        .unwrap_or(false);
    if uses_gsap && !has_gsap_script {
        inject.push_str(&format!("<script src=\"{HF_GSAP_CDN}\"></script>"));
    }
    if uses_three && !has_three_script {
        inject.push_str(&format!("<script src=\"{HF_THREE_CDN}\"></script>"));
    }
    inject.push_str(hf_runtime_shim());

    let mut out = html.to_string();
    if let Some(pos) = out.to_ascii_lowercase().find("<head") {
        if let Some(end) = out[pos..].find('>') {
            out.insert_str(pos + end + 1, &inject);
        }
    } else if let Some(pos) = out.to_ascii_lowercase().find("<body") {
        out.insert_str(pos, &inject);
    } else {
        out.insert_str(0, &inject);
    }

    // Render frame 0 after the model's script has registered its callbacks.
    let seek = "<script>try{window.__hfSeekRender(window.__hfThreeTime||0);}catch(e){}</script>";
    if let Some(pos) = out.to_ascii_lowercase().rfind("</body>") {
        out.insert_str(pos, seek);
    } else {
        out.push_str(seek);
    }
    out
}

/// Byte spans of every HTML tag, skipping comments and script/style bodies so
/// JS `<` comparisons are never mistaken for markup.
fn hf_tag_spans(html: &str) -> Vec<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            // Advance to the next UTF-8 character boundary. Slicing
            // html[i..] on a byte inside a multibyte character (e.g. an em
            // dash in a headline) panicked the render task.
            while i < bytes.len() && !html.is_char_boundary(i) {
                i += 1;
            }
            continue;
        }
        if html[i..].starts_with("<!--") {
            if let Some(rel) = html[i + 4..].find("-->") {
                i += 4 + rel + 3;
            } else {
                break;
            }
            continue;
        }
        let mut j = i + 1;
        let mut quote = 0u8;
        while j < bytes.len() {
            let b = bytes[j];
            if quote == 0 {
                if b == b'"' || b == b'\'' {
                    quote = b;
                } else if b == b'>' {
                    break;
                }
            } else if b == quote {
                quote = 0;
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let end = j + 1;
        let lower = html[i..end].to_ascii_lowercase();
        spans.push((i, end));
        i = end;
        let name_end = lower[1..]
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .map(|k| k + 1)
            .unwrap_or(lower.len());
        let name = &lower[1..name_end];
        if (name == "script" || name == "style") && !lower.trim_end().ends_with("/>") {
            let close = format!("</{}", name);
            if let Some(rel) = html[end..].to_ascii_lowercase().find(&close) {
                i = end + rel;
            }
        }
    }
    spans
}

fn hf_tag_meta(tag: &str) -> (String, bool, bool) {
    let t = tag.trim_start_matches('<').trim_start();
    let is_end = t.starts_with('/');
    let rest = t.trim_start_matches('/').trim_start();
    let name = rest
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    (name, is_end, tag.trim_end().ends_with("/>"))
}

fn hf_is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn hf_tag_attr(tag: &str, name: &str) -> Option<String> {
    let pattern = format!(r#"(?is)\b{}\s*=\s*["']([^"']*)["']"#, regex::escape(name));
    regex::Regex::new(&pattern)
        .ok()
        .and_then(|re| re.captures(tag))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn hf_set_tag_attr(tag: &str, name: &str, value: &str) -> String {
    let pattern = format!(r#"(?is)\b{}\s*=\s*["'][^"']*["']"#, regex::escape(name));
    if let Ok(re) = regex::Regex::new(&pattern) {
        if re.is_match(tag) {
            let rep = format!("{}=\"{}\"", name, value);
            return re.replace(tag, rep.as_str()).to_string();
        }
    }
    let Some(pos) = tag.rfind('>') else {
        return tag.to_string();
    };
    let (before, after) = tag.split_at(pos);
    format!("{} {}=\"{}\"{}", before.trim_end(), name, value, after)
}

fn hf_remove_tag_attr(tag: &str, name: &str) -> String {
    let pattern = format!(r#"(?is)\s+{}\s*=\s*["'][^"']*["']"#, regex::escape(name));
    regex::Regex::new(&pattern)
        .map(|re| re.replace_all(tag, "").to_string())
        .unwrap_or_else(|_| tag.to_string())
}

fn hf_timeline_id(html: &str) -> Option<String> {
    let patterns = [
        r#"(?s)window\.__timelines\s*\[\s*["']([^"']+)["']\s*\]"#,
        r#"(?s)__timelines\s*\[\s*["']([^"']+)["']\s*\]"#,
        r#"(?s)const\s+id\s*=\s*["']([^"']+)["']"#,
    ];
    for pattern in patterns {
        if let Ok(re) = regex::Regex::new(pattern) {
            if let Some(id) = re
                .captures(html)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
            {
                return Some(id);
            }
        }
    }
    None
}

fn hf_resolution_dims(resolution: Option<&str>) -> (&'static str, &'static str) {
    match resolution.unwrap_or("").to_ascii_lowercase().as_str() {
        "portrait" => ("1080", "1920"),
        "square" => ("1080", "1080"),
        _ => ("1920", "1080"),
    }
}

/// Normalize the standalone composition root and its timed children.
///
/// Models regularly put `data-composition-id` on the first scene instead of the
/// root. The renderer then treats that scene as the composition and renders
/// only its 12 s, even though the root declares the full 80 s narration. Move
/// the identity, dimensions and duration to the root, make the timeline key
/// match, and rebase scene text onto the scene windows. This is idempotent.
fn hf_normalize_composition_root(html: &str, resolution: Option<&str>) -> String {
    let spans = hf_tag_spans(html);
    if spans.is_empty() {
        return html.to_string();
    }
    let Some((bs, be)) = spans
        .iter()
        .copied()
        .find(|(s, e)| hf_tag_meta(&html[*s..*e]).0 == "body")
    else {
        return html.to_string();
    };
    let body_tag = &html[bs..be];
    let mut nested_id: Option<String> = None;
    let mut nested_w: Option<String> = None;
    let mut nested_h: Option<String> = None;
    let mut scenes: Vec<(f64, f64)> = Vec::new();
    let mut depth = 0usize;
    let mut in_body = false;
    for (s, e) in &spans {
        if *s == bs {
            in_body = true;
            depth = 0;
            continue;
        }
        if !in_body {
            continue;
        }
        let tag = &html[*s..*e];
        let (name, is_end, self_closing) = hf_tag_meta(tag);
        if is_end {
            if depth > 0 {
                depth -= 1;
            }
            continue;
        }
        if depth == 0 {
            if let (Some(st), Some(du)) = (
                hf_tag_attr(tag, "data-start"),
                hf_tag_attr(tag, "data-duration"),
            ) {
                if let (Ok(st), Ok(du)) = (st.parse::<f64>(), du.parse::<f64>()) {
                    scenes.push((st, du));
                }
            }
        }
        if nested_id.is_none() {
            if let Some(v) = hf_tag_attr(tag, "data-composition-id") {
                if !v.trim().is_empty() {
                    nested_id = Some(v);
                }
            }
        }
        if nested_w.is_none() {
            if let Some(v) = hf_tag_attr(tag, "data-width") {
                if !v.trim().is_empty() {
                    nested_w = Some(v);
                }
            }
        }
        if nested_h.is_none() {
            if let Some(v) = hf_tag_attr(tag, "data-height") {
                if !v.trim().is_empty() {
                    nested_h = Some(v);
                }
            }
        }
        if !hf_is_void(&name) && !self_closing {
            depth += 1;
        }
    }
    if scenes.is_empty() {
        return html.to_string();
    }

    let (def_w, def_h) = hf_resolution_dims(resolution);
    let id = hf_timeline_id(html)
        .or_else(|| hf_tag_attr(body_tag, "data-composition-id"))
        .filter(|v| !v.trim().is_empty())
        .or(nested_id)
        .unwrap_or_else(|| format!("hf-{}", short_hash(html)));
    let width = hf_tag_attr(body_tag, "data-width")
        .filter(|v| !v.trim().is_empty())
        .or(nested_w)
        .unwrap_or_else(|| def_w.to_string());
    let height = hf_tag_attr(body_tag, "data-height")
        .filter(|v| !v.trim().is_empty())
        .or(nested_h)
        .unwrap_or_else(|| def_h.to_string());
    let max_end = scenes
        .iter()
        .map(|(start, dur)| start + dur)
        .fold(0.0_f64, f64::max);
    let root_duration = hf_tag_attr(body_tag, "data-duration")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| if v + 0.05 < max_end { max_end } else { v })
        .unwrap_or(max_end);

    let mut new_body = body_tag.to_string();
    new_body = hf_set_tag_attr(&new_body, "data-composition-id", &id);
    new_body = hf_set_tag_attr(&new_body, "data-root", "true");
    new_body = hf_set_tag_attr(&new_body, "data-width", &width);
    new_body = hf_set_tag_attr(&new_body, "data-height", &height);
    new_body = hf_set_tag_attr(&new_body, "data-duration", &format!("{:.3}", root_duration));
    if hf_tag_attr(&new_body, "data-start").as_deref() == Some("0") {
        new_body = hf_remove_tag_attr(&new_body, "data-start");
    }

    let mut replacements: Vec<(usize, usize, String)> = vec![(bs, be, new_body)];
    for (s, e) in &spans {
        if *s == bs {
            continue;
        }
        let tag = &html[*s..*e];
        if hf_tag_attr(tag, "data-composition-id").is_some() {
            replacements.push((*s, *e, hf_remove_tag_attr(tag, "data-composition-id")));
        }
    }

    // Rebase headline/body timing onto the scene's window. Absolute child
    // starts on a fixed 5 s cadence put scene-3 copy inside scene-2 and leave
    // the rest of each 12-19 s scene empty. The model's GSAP timeline already
    // fades children in/out; the framework window should be the scene window.
    let mut depth = 0usize;
    let mut in_body = false;
    let mut current: Option<(f64, f64)> = None;
    for (s, e) in &spans {
        if *s == bs {
            in_body = true;
            depth = 0;
            continue;
        }
        if !in_body {
            continue;
        }
        let tag = &html[*s..*e];
        let (name, is_end, self_closing) = hf_tag_meta(tag);
        if is_end {
            if depth > 0 {
                depth -= 1;
            }
            if depth == 0 {
                current = None;
            }
            continue;
        }
        if depth == 0 && !hf_is_void(&name) {
            if let (Some(st), Some(du)) = (
                hf_tag_attr(tag, "data-start"),
                hf_tag_attr(tag, "data-duration"),
            ) {
                if let (Ok(st), Ok(du)) = (st.parse::<f64>(), du.parse::<f64>()) {
                    current = Some((st, du));
                }
            }
        } else if depth >= 1 {
            let class = hf_tag_attr(tag, "class").unwrap_or_default();
            let is_text = class.split_whitespace().any(|c| {
                matches!(
                    c,
                    "scene-title"
                        | "scene-body"
                        | "scene-bg"
                        | "code-block"
                        | "badge"
                        | "cta-btn"
                        | "metric"
                )
            });
            if is_text
                && hf_tag_attr(tag, "data-start").is_some()
                && hf_tag_attr(tag, "data-duration").is_some()
            {
                if let Some((st, du)) = current {
                    let mut nt = hf_set_tag_attr(tag, "data-start", &format!("{:.3}", st));
                    nt = hf_set_tag_attr(&nt, "data-duration", &format!("{:.3}", du));
                    replacements.push((*s, *e, nt));
                }
            }
        }
        if !hf_is_void(&name) && !self_closing {
            depth += 1;
        }
    }

    replacements.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = html.to_string();
    for (s, e, rep) in replacements {
        if s <= e && e <= out.len() && out.is_char_boundary(s) && out.is_char_boundary(e) {
            out.replace_range(s..e, &rep);
        }
    }
    // The runtime owns playback; a registered timeline must stay paused.
    out = out.replace("tl.play();", "").replace("tl.play()", "");
    out
}

async fn hf_narration_duration(ctx: &ToolExecutionContext) -> Option<f64> {
    let wid = ctx.workflow_id?;
    sqlx::query_scalar::<_, f64>(
        "SELECT (metadata->>'duration_seconds')::float8
           FROM workflow_artifacts
          WHERE workflow_id = $1 AND stage LIKE 'narration%'
            AND metadata->>'duration_seconds' IS NOT NULL
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten()
}

/// A 12 s render under an 80 s narration is a silent quality failure that
/// downstream muxing turns into either a truncated video or an audio-only
/// deliverable. Fail at the render boundary with the exact expected length.
async fn hf_render_duration_error(local_path: &str, ctx: &ToolExecutionContext) -> Option<String> {
    // Per-scene services (education, product mockup) legitimately render one
    // scene at a time and merge later; comparing each scene with the full
    // narration would hard-loop them. Enforce full-length matching only for the
    // single-composition landing-page sample.
    let wid = ctx.workflow_id?;
    let service: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(metadata->>'service_type', metadata->>'service_slug')
           FROM app_workflows WHERE id = $1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    if !matches!(service.as_deref(), Some("landing_page")) {
        return None;
    }
    let expected = hf_narration_duration(ctx).await?;
    let meta = match crate::core::analyze_video(local_path) {
        Ok(meta) => meta,
        Err(e) => {
            return Some(format!(
                "❌ hyperframes_render failed: rendered file cannot be probed ({e})"
            ))
        }
    };
    if !meta.has_video {
        return Some("❌ hyperframes_render failed: rendered file has no video stream".to_string());
    }
    let tolerance = (expected * 0.15).max(2.0);
    if (meta.duration_seconds - expected).abs() > tolerance {
        return Some(format!(
            "❌ hyperframes_render failed: rendered {:.1}s but the narration is {:.1}s. The ROOT element that carries data-composition-id must declare data-duration=\"{:.3}\" and the scenes must span the whole narration from SCENE_TIMELINE_JSON. Do not put data-composition-id on a scene. Rebuild the composition and render again.",
            meta.duration_seconds, expected, expected
        ));
    }
    None
}

/// Pick readable ink for a palette background using relative luminance.
/// A near-white page gets dark text; a dark page gets light text. This is a
/// safety net for model CSS that references `var(--fg)` without defining it.
fn hf_contrast_ink(bg: &str) -> &'static str {
    let h = bg.trim().trim_start_matches('#');
    let nib = |s: &str| u8::from_str_radix(s, 16).ok();
    let rgb = if h.len() == 3 {
        Some((
            nib(&h[0..1]).map(|v| v * 17),
            nib(&h[1..2]).map(|v| v * 17),
            nib(&h[2..3]).map(|v| v * 17),
        ))
    } else if h.len() >= 6 {
        Some((nib(&h[0..2]), nib(&h[2..4]), nib(&h[4..6])))
    } else {
        None
    };
    let (r, g, b) = match rgb {
        Some((Some(r), Some(g), Some(b))) => (r, g, b),
        _ => return "#F7F7F5",
    };
    let lin = |c: u8| {
        let v = c as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    if lum > 0.5 {
        "#111111"
    } else {
        "#F7F7F5"
    }
}

/// Define the palette's background/ink as CSS variables *before* the model's
/// global CSS. Models routinely write `background: var(--bg)` or
/// `color: var(--fg)` but only supply the raw palette, which renders
/// white-on-white (or black-on-black). The model's own `:root` rules still
/// override these defaults.
fn hf_palette_css(bg: &str, comp: &Value) -> String {
    let ink = hf_contrast_ink(bg);
    let muted = if ink == "#111111" {
        "rgba(17,17,17,0.70)"
    } else {
        "rgba(247,247,245,0.70)"
    };
    let mut css = format!(
        "--bg:{bg};--background:{bg};--base:{bg};--surface:{bg};\
         --fg:{ink};--text:{ink};--foreground:{ink};--ink:{ink};--muted:{muted};"
    );
    if let Some(accent) = comp
        .get("palette")
        .and_then(|p| p.get("accent"))
        .and_then(|v| v.as_str())
    {
        css.push_str(&format!("--accent:{accent};"));
    }
    css
}

/// Assemble a HyperFrames document from LLM-authored *fragments*. The model
/// supplies its own CSS, scene HTML and GSAP timeline JS; this function only
/// places them in the technical envelope HyperFrames requires. It makes NO
/// visual decisions — no templates, no fixed layouts, no preset archetypes.
fn assemble_composition(comp: &Value, wid: Option<uuid::Uuid>) -> Result<String, String> {
    let id = wid
        .map(|w| format!("hf_{}", short_hash(&w.to_string())))
        .unwrap_or_else(|| format!("hf_{}", short_hash(&comp.to_string())));
    let duration = comp
        .get("duration")
        .and_then(|v| v.as_f64())
        .filter(|v| *v >= 1.0 && *v <= 600.0)
        .unwrap_or(30.0);
    let scenes = comp
        .get("scenes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "❌ composition.scenes must be an array".to_string())?;
    if scenes.is_empty() {
        return Err("❌ composition.scenes must contain at least one scene".to_string());
    }
    let global_css = comp
        .get("global_css")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let timeline_js = comp
        .get("timeline_js")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let bg = comp
        .get("palette")
        .and_then(|p| p.get("bg"))
        .and_then(|v| v.as_str())
        .unwrap_or("#0B0B0F");
    let segment = duration / scenes.len() as f64;
    let palette_css = hf_palette_css(bg, comp);

    let mut html = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>html,body{{margin:0;width:100%;height:100%;background:{bg}}}#composition-root{{width:100%;height:100%;position:relative}}:root{{{palette_css}}}</style><style>{global_css}</style></head><body><div id=\"composition-root\" data-composition-id=\"{id}\" data-duration=\"{duration:.3}\">"
    );
    for (index, scene) in scenes.iter().enumerate() {
        let markup = scene
            .get("html")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("❌ composition.scenes[{index}].html is required"))?;
        let css = scene.get("css").and_then(|v| v.as_str()).unwrap_or("");
        let start = scene
            .get("start")
            .and_then(|v| v.as_f64())
            .unwrap_or(index as f64 * segment);
        let scene_duration = scene
            .get("duration")
            .and_then(|v| v.as_f64())
            .unwrap_or(segment);
        let already_clipped = markup.contains("class=\"clip\"") || markup.contains("class='clip'");
        if already_clipped {
            // The model already authored a timed clip — do not nest clips.
            html.push_str(&format!("<style>{css}</style>{markup}"));
        } else {
            html.push_str(&format!(
                "<style>{css}</style><div id=\"scene-{scene_index}\" class=\"clip\" data-start=\"{start:.3}\" data-duration=\"{scene_duration:.3}\" style=\"position:absolute;inset:0\">{markup}</div>",
                scene_index = index + 1
            ));
        }
    }
    html.push_str("<script>");
    html.push_str(&timeline_js.replace("__COMPOSITION_ID__", &id));
    html.push_str(&format!(
        "window.__timelines=window.__timelines||{{}};if(!window.__timelines[\"{id}\"]){{window.__timelines[\"{id}\"]=(typeof tl!=='undefined'?tl:gsap.timeline({{paused:true}}));}}</script></body></html>"
    ));
    Ok(html)
}

/// HyperFrames canvas size comes from the root's data-width/data-height, not
/// from a hard-coded style in the model's HTML. Enforce the requested
/// destination so a social video cannot render as a 1280x240 banner.
fn enforce_canvas(html: &str, resolution: Option<&str>) -> String {
    let (width, height) = match resolution.unwrap_or("").to_ascii_lowercase().as_str() {
        "portrait" => ("1080", "1920"),
        "square" => ("1080", "1080"),
        _ => ("1920", "1080"),
    };
    let mut out = html.to_string();
    let lower = out.to_ascii_lowercase();
    if let Some(pos) = lower.find("data-composition-id") {
        let start = out[..pos].rfind('<').unwrap_or(0);
        if let Some(end_rel) = out[pos..].find('>') {
            let end = pos + end_rel;
            let tag = out[start..=end].to_string();
            if !tag.contains("data-width") {
                let fixed = tag.replace(
                    '>',
                    &format!(" data-width=\"{width}\" data-height=\"{height}\">"),
                );
                out.replace_range(start..=end, &fixed);
            }
        }
    }
    out
}

/// Mechanically repair a model-authored composition so it satisfies the
/// HyperFrames *technical* contract. This does NOT generate visuals, layouts or
/// templates: every creative decision stays in the model's HTML/CSS/JS. We only
/// add the framework plumbing (root ids/duration, clip classes and timings, a
/// paused timeline registry) that the model routinely forgets.
fn normalize_hyperframes_html(html: &str, workflow_id: Option<uuid::Uuid>) -> String {
    let id = workflow_id
        .map(|w| format!("hf_{}", short_hash(&w.to_string())))
        .unwrap_or_else(|| format!("hf_{}", short_hash(html)));

    // Root duration: prefer an explicit value, otherwise the longest scene
    // duration, otherwise a safe default. Never alters the authored visuals.
    let mut duration = 0.0_f64;
    for part in html.split("data-duration=\"").skip(1) {
        if let Some(end) = part.find('"') {
            if let Ok(v) = part[..end].parse::<f64>() {
                duration = duration.max(v);
            }
        }
    }
    if duration <= 0.0 {
        duration = 30.0;
    }
    let duration_s = format!("{duration:.3}");

    let mut out = html.to_string();

    // 1. Root element: first element after <body>, or the first <div>.
    let body_end = out
        .to_ascii_lowercase()
        .find("<body")
        .and_then(|p| out[p..].find('>').map(|e| p + e + 1));
    let root_start = body_end
        .and_then(|p| out[p..].find('<').map(|r| p + r))
        .or_else(|| out.find("<div"));
    if let Some(rs) = root_start {
        if let Some(re) = out[rs..].find('>').map(|e| rs + e) {
            let tag = out[rs..=re].to_string();
            let mut fixed = tag.clone();
            if !fixed.contains("data-composition-id") {
                fixed = fixed.replace('>', &format!(" data-composition-id=\"{id}\">"));
            }
            if !fixed.contains("data-duration") {
                fixed = fixed.replace('>', &format!(" data-duration=\"{duration_s}\">"));
            }
            if let Some(sp) = fixed.find("style=\"") {
                let insert = sp + "style=\"".len();
                fixed.insert_str(insert, "width:100%;height:100%;");
            } else {
                fixed = fixed.replace('>', " style=\"width:100%;height:100%\">");
            }
            out.replace_range(rs..=re, &fixed);
        }
    }

    // 2. Timed scenes: tag model-authored scene/slide elements as clips and
    // assign even timings only where the model omitted them.
    let scene_count = {
        let lower = out.to_ascii_lowercase();
        lower.matches("class=\"scene").count()
            + lower.matches("class=\"slide").count()
            + lower.matches("class=\"clip").count()
            + lower.matches("class='scene").count()
    }
    .max(1);
    let segment = duration / scene_count as f64;
    let mut index = 0usize;
    let mut search = 0usize;
    while let Some(hay) = out.get(search..) {
        let hay_lower = hay.to_ascii_lowercase();
        let Some(rel) = hay_lower
            .find("class=\"scene")
            .or_else(|| hay_lower.find("class=\"slide"))
            .or_else(|| hay_lower.find("class=\"clip"))
        else {
            break;
        };
        let start = search + rel;
        let Some(tag_end_rel) = out.get(start..).and_then(|h| h.find('>')) else {
            break;
        };
        let tag_end = start + tag_end_rel;
        let mut tag = out[start..=tag_end].to_string();
        if !tag.contains("clip") {
            if let Some(cq) = tag.find("class=\"") {
                tag.insert_str(cq + "class=\"".len(), "clip ");
            }
        }
        if !tag.contains("data-start") {
            let s = (index as f64 * segment).max(0.0);
            tag = tag.replace('>', &format!(" data-start=\"{s:.3}\">"));
        }
        if !tag.contains("data-duration") {
            tag = tag.replace('>', &format!(" data-duration=\"{segment:.3}\">"));
        }
        out.replace_range(start..=tag_end, &tag);
        index += 1;
        // `tag.len()` is the length of the REWRITTEN tag. Never assume the
        // resulting byte offset is a char boundary in the new document; a
        // scene whose text starts with an em dash used to panic here
        // (`byte index 4280 is not a char boundary`).
        search = start + tag.len();
        while search < out.len() && !out.is_char_boundary(search) {
            search += 1;
        }
        if search >= out.len() {
            break;
        }
        if index >= scene_count + 4 {
            break;
        }
    }

    // 3. Timeline registry: HyperFrames seeks this paused GSAP timeline. The
    // model's own GSAP animations are untouched; this only registers them.
    if !out.contains("window.__timelines") {
        let script = format!(
            "<script>if(window.gsap){{window.__timelines=window.__timelines||{{}};window.__timelines[\"{id}\"]=gsap.timeline({{paused:true}});}}</script>"
        );
        if let Some(pos) = out.to_ascii_lowercase().rfind("</body>") {
            out.insert_str(pos, &script);
        } else {
            out.push_str(&script);
        }
    }
    out
}

/// The render budget must never fake success. The old counter lived in process
/// memory and counted *attempts*, so after 6 calls it returned a
/// "RENDER_BUDGET_EXCEEDED" string that the orchestrator treated as success and
/// moved to mux with zero saved videos — the final artifact was narration only.
/// Count only renders that actually produced a cloud artifact, and when the
/// ceiling is reached hand the agent the real URLs so it can finish honestly.
async fn render_budget_exceeded(ctx: &ToolExecutionContext) -> Option<String> {
    let Some(wid) = ctx.workflow_id else {
        return None;
    };
    let urls: Vec<String> = sqlx::query_scalar(
        "SELECT storage_url FROM workflow_artifacts
          WHERE workflow_id = $1 AND artifact_type = 'video_url'
            AND storage_url IS NOT NULL AND stage LIKE 'render:%'
          ORDER BY created_at DESC",
    )
    .bind(wid)
    .fetch_all(&ctx.app_state.db_pool)
    .await
    .unwrap_or_default();
    if urls.len() < 12 {
        return None;
    }
    let mut message = format!(
        "✅ Render ceiling reached — {} scenes are already rendered. Use them; do NOT render again.\n",
        urls.len()
    );
    for url in urls.iter().take(12) {
        message.push_str(&format!("- {url}\n"));
    }
    message.push_str(
        "NEXT: call add_audio with the most recent URL as input_file, narration.mp3 as audio_file, then review_video and submit_final_answer.",
    );
    Some(message)
}

/// HyperFrames composition contract gate. The framework ONLY renders timed
/// elements declared as `class="clip"` with `data-start`/`data-duration`, and
/// seeks a paused timeline registered at `window.__timelines["<id>"]`. Agents
/// that write CSS `.active` toggles produce a valid-looking HTML that renders
/// as a blank background — reject it BEFORE spending a 5-10 minute render.
fn hyperframes_contract_error(html: &str) -> Option<String> {
    let mut missing: Vec<&str> = Vec::new();
    if !html.contains("data-composition-id") {
        missing.push("root data-composition-id");
    }
    if !html.contains("data-duration") {
        missing.push("root data-duration");
    }
    if !html.contains("class=\"clip\"") && !html.contains("class='clip'") {
        missing.push("at least one class=\"clip\" timed scene");
    }
    if !html.contains("data-start") {
        missing.push("scene data-start");
    }
    if !html.contains("window.__timelines") {
        missing.push("window.__timelines registration of one paused gsap.timeline");
    }
    // Pure CSS/SVG typography and motion graphics are legitimate. The old gate
    // required real media and ≥2 scenes, which rejected good kinetic-type
    // work; the shim's lint, snapshot review and flat-frame QA catch blank
    // output instead.
    // A minimal HTML that only satisfies the structural checks is still a
    // quality failure. Reject debug/placeholder compositions explicitly.
    let lower_html = html.to_ascii_lowercase();
    if [
        "scene 1 -",
        "scene 2 -",
        "lorem ipsum",
        "placeholder",
        "test composition",
        "hello world",
    ]
    .iter()
    .any(|needle| lower_html.contains(needle))
    {
        missing.push("real scene content — placeholder/debug text found");
    }
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "❌ hyperframes_render REJECTED: HTML violates the HyperFrames composition contract (missing: {}). \
             Build a standalone root <div data-composition-id=\"id\" data-duration=\"N\">; make every scene \
             <section class=\"clip\" data-start=\"…\" data-duration=\"…\">; register exactly one paused \
             gsap.timeline at window.__timelines[\"id\"] and animate CHILD nodes with gsap.fromTo. \
             Do NOT use .active CSS toggles, opacity:0 on untimed scenes, or display/visibility/autoAlpha \
             tweens on a .clip. Rewrite the HTML and call hyperframes_render again.",
            missing.join(", ")
        ))
    }
}

/// MANDATORY owner policy: no media may live on the application server or be
/// embedded in HTML as a data URI. Every `<img>`/`<video>` source referenced by
/// a composition must point at a cloud bucket. External sources (e.g. raw
/// `images.pexels.com` URLs the agent copied from a search result) are
/// downloaded transiently, uploaded to our cloud storage, and the src is
/// rewritten to the returned cloud URL before rendering.
async fn cloudify_composition_media(html: &str, ctx: &ToolExecutionContext) -> String {
    let mut matches = Vec::new();
    let mut pos = 0usize;
    while pos < html.len() {
        let Some(rel) = html[pos..].find("src=\"") else {
            break;
        };
        let start = pos + rel + "src=\"".len();
        let Some(end_rel) = html[start..].find('"') else {
            break;
        };
        let end = start + end_rel;
        let src = html[start..end].to_string();
        if !src.is_empty() {
            // A <script src> is code, not media. Uploading gsap.min.js as an
            // image and rewriting the tag removed the runtime and made the
            // shim report missing_gsap_script on every retry.
            let tag_start = html[..start].rfind('<').unwrap_or(0);
            let tag_prefix = html[tag_start..start].to_ascii_lowercase();
            if !tag_prefix.starts_with("<script")
                && !tag_prefix.starts_with("<link")
                && !tag_prefix.starts_with("<iframe")
            {
                matches.push((start, end, src));
            }
        }
        pos = end + 1;
    }
    if matches.is_empty() {
        return html.to_string();
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    let mut out = html.to_string();
    for (start, end, src) in matches.into_iter().rev().take(6) {
        let lower = src.to_ascii_lowercase();
        // Already in a cloud bucket (or embedded) — leave untouched.
        if lower.starts_with("data:")
            || lower.contains("backblazeb2.com")
            || lower.contains("r2.dev")
            || lower.contains("amazonaws.com")
            || lower.contains("videosync.ink")
        {
            continue;
        }
        let (ext, mime) = if lower.contains(".png") {
            ("png", "image/png")
        } else if lower.contains(".webp") {
            ("webp", "image/webp")
        } else if lower.contains(".gif") {
            ("gif", "image/gif")
        } else if lower.contains(".mp4") {
            ("mp4", "video/mp4")
        } else if lower.contains(".webm") {
            ("webm", "video/webm")
        } else {
            ("jpg", "image/jpeg")
        };
        let bytes = if lower.starts_with("http") {
            match client.get(&src).send().await {
                Ok(response) if response.status().is_success() => match response.bytes().await {
                    Ok(b) if b.len() > 1_000 && b.len() < 5_000_000 => b.to_vec(),
                    _ => continue,
                },
                _ => continue,
            }
        } else {
            match tokio::fs::read(&src).await {
                Ok(b) if b.len() > 1_000 => b,
                _ => continue,
            }
        };
        let tmp = format!("/tmp/hf_media_{}.{}", uuid::Uuid::new_v4(), ext);
        if tokio::fs::write(&tmp, &bytes).await.is_err() {
            continue;
        }
        let cloud_url = match crate::cloud_storage::upload_local_file_to_cloud(
            &tmp,
            mime,
            ctx.user_id.unwrap_or(0),
            &ctx.session_id,
            ctx.workflow_id,
            &ctx.app_state,
        )
        .await
        {
            Ok(url) => url,
            Err(e) => {
                tracing::warn!("cloudify_composition_media: upload failed for {src}: {e}");
                let _ = tokio::fs::remove_file(&tmp).await;
                continue;
            }
        };
        let _ = tokio::fs::remove_file(&tmp).await;
        out.replace_range(start..end, &cloud_url);
    }
    out
}

/// Short, stable content hash used for content-addressed artifact cache keys.
/// A workflow may render many different HTML compositions (one per scene);
/// caching by stage alone would return scene 1 for every subsequent scene.
fn short_hash(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    digest
        .iter()
        .take(12)
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// Cached artifacts hold presigned B2/R2 URLs (7-day expiry here). Reusing an
/// expired URL is worse than a cache miss: ffmpeg receives a 403 XML body and
/// fails with "moov atom not found". Treat expired URLs as a cache miss.
fn presigned_url_alive(url: &str) -> bool {
    let Some(query) = url.split('?').nth(1) else {
        return true; // durable/public URL
    };
    let mut issued: Option<u64> = None;
    let mut lifetime: Option<u64> = None;
    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        let key = kv.next().unwrap_or("");
        let value = kv.next().unwrap_or("");
        if key.eq_ignore_ascii_case("X-Amz-Date") {
            // SigV4 format: 20261123T120000Z — NOT an epoch integer.
            issued = chrono::NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%SZ")
                .ok()
                .map(|dt| dt.and_utc().timestamp() as u64);
        } else if key.eq_ignore_ascii_case("X-Amz-Expires") {
            lifetime = value.parse::<u64>().ok();
        }
    }
    match (issued, lifetime) {
        (Some(date), Some(expires)) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            now < date.saturating_add(expires).saturating_sub(60)
        }
        // Unknown signing scheme — do not falsely invalidate.
        _ => true,
    }
}

/// Retry function with exponential backoff for handling vectorization delays
async fn retry_with_exponential_backoff<F, Fut, T, E>(
    mut operation: F,
    max_retries: u32,
    initial_delay_ms: u64,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut delay = initial_delay_ms;
    for attempt in 0..max_retries {
        if attempt > 0 {
            tracing::info!(
                "🔄 Retry attempt {}/{} (waiting {}ms)",
                attempt + 1,
                max_retries,
                delay
            );
        }
        match operation().await {
            Ok(result) => return Ok(result),
            Err(e) => {
                if attempt == max_retries - 1 {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
                delay *= 2; // Exponential backoff
            }
        }
    }
    unreachable!()
}

/// Helper function to ensure all output files are in the outputs/ directory
fn ensure_outputs_directory(file_path: &str) -> String {
    // If path is already in outputs/ or starts with outputs/, return as is
    if file_path.starts_with("outputs/") || file_path.starts_with("./outputs/") {
        return file_path.to_string();
    }

    // Preserve any caller-supplied relative subdirectory (e.g.
    // `generated/<n>/<session>/output.mp4`). Collapsing these down to a bare
    // filename silently redirected renders away from the path the agent and the
    // pipeline expected, leaving 0-byte placeholders at the declared location
    // (Oct 19 2026: education renders "succeeded" but every attempt published a
    // 0-byte output.mp4 and failed the artifact guard).
    if !file_path.is_empty() && !std::path::Path::new(file_path).is_absolute() {
        if let Some(parent) = std::path::Path::new(file_path).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
                return file_path.to_string();
            }
        }
    }

    // Bare filename (or absolute path): extract just the filename and root it
    // under outputs/.
    let filename = std::path::Path::new(file_path)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or(file_path);

    // Return path with outputs/ prefix
    format!("outputs/{}", filename)
}

/// Resolve the local output path to upload from an `auto_generate_video` result.
///
/// Prefers the path the inner tool actually reported (`📥 Output: <path>`),
/// falling back to the requested `output_file`. The two can differ because the
/// inner tool normalises its path via `ensure_outputs_directory`.
fn reported_output_path(result: &str, requested: &str) -> String {
    for line in result.lines() {
        if let Some(rest) = line.trim().strip_prefix("📥 Output:") {
            let path = rest.trim();
            if !path.is_empty() && !path.starts_with("http") && std::path::Path::new(path).exists()
            {
                return path.to_string();
            }
        }
    }
    requested.to_string()
}

/// Verify a render produced real bytes before it is uploaded or reported as a
/// success. Returns an `❌`-prefixed error when the artifact is missing/empty.
///
/// A failed ffmpeg merge can still leave the inner result looking successful, so
/// without this check a 0-byte `output.mp4` was uploaded and the pipeline
/// retried the delivery to death (Oct 19 2026).
fn check_rendered_artifact(output_file: &str) -> Option<String> {
    // With the FFmpeg MCP the local file is a marker, not the render itself.
    if std::env::var("FFMPEG_MCP_URL").is_ok() {
        return None;
    }
    let size = std::fs::metadata(output_file).map(|m| m.len()).unwrap_or(0);
    if size < 50_000 {
        tracing::warn!(
            "auto_generate_video: render produced {size} bytes at {output_file} (minimum 50000)"
        );
        return Some(format!(
            "❌ auto_generate_video failed: render produced {size} bytes at {output_file} \
             (minimum 50000). The render did not produce a usable video — do not treat this \
             as success."
        ));
    }
    None
}

/// Context needed for tool execution to save outputs to DB and vectorize them
#[derive(Clone)]
pub struct ToolExecutionContext {
    pub session_id: String,
    pub user_id: Option<i32>,
    pub app_state: Arc<AppState>,
    pub workflow_id: Option<uuid::Uuid>,
}

struct ToolExecutionNodeStart {
    node_key: String,
    cached_result: Option<String>,
}

/// Hard tool deny-list. Returns an error JSON (which the model reads as a tool
/// result and course-corrects) instead of letting a doomed call burn the
/// workflow cap.
///
/// Two layers:
/// 1. Blender is a **policy switch, not a capability probe**. The renderer is
///    reachable on the CPU media node, so an existence/health check would say
///    "available" and then hang for 30+ minutes. `BLENDER_TOOLS_ENABLED`
///    defaults to off; every `blender_*` call is refused with a pointer to
///    `hyperframes_render`.
/// 2. Clipping workflows additionally refuse 3D/animation generation
///    (`auto_generate_video`, Manim, `run_director`) because those tools cannot
///    clip source video and previously hung until the 6h cap.
async fn service_tool_deny(tool_name: &str, ctx: &ToolExecutionContext) -> Option<String> {
    if tool_name.starts_with("blender_") && !blender_tools_enabled() {
        tracing::warn!("🚫 tool '{}' denied: Blender disabled (no GPU)", tool_name);
        return Some(format!(
            r#"{{"error":"Tool '{tool_name}' is disabled on this deployment (no GPU; BLENDER_TOOLS_ENABLED is off). Do NOT retry Blender. Render the visual with hyperframes_render(html=..., resolution=...) instead — use CSS perspective, layered parallax, gradients and shadows for 3D-looking depth."}}"#,
        ));
    }

    const DENIED_EXACT: &[&str] = &[
        "auto_generate_video",
        "generate_long_form_video",
        "manim_execute_script",
        "run_director",
    ];
    let hit = DENIED_EXACT.contains(&tool_name)
        || tool_name.starts_with("blender_")
        || tool_name.starts_with("manim_");
    if !hit {
        return None;
    }
    // Hard deny for delegating tools and manim — no metadata lookup needed.
    // These are ALWAYS disabled for landing/education sample generation.
    if tool_name == "run_director"
        || tool_name == "auto_generate_video"
        || tool_name == "generate_long_form_video"
        || tool_name == "manim_execute_script"
        || tool_name.starts_with("manim_")
    {
        tracing::warn!("🚫 tool '{}' denied (delegating/manim disabled)", tool_name);
        return Some(format!(
            r#"{{"error":"Tool '{tool_name}' is disabled on this deployment. Do NOT retry. For rendering use hyperframes_render(html=..., resolution=...) with CPU-based HTML/CSS composition. For diagrams/charts use d3 inside hyperframes_render. Never call manim or blender."}}"#
        ));
    }

    let wid = ctx.workflow_id?;
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT metadata->>'service_slug' AS slug, metadata->>'service_type' AS stype \
         FROM app_workflows WHERE id = $1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    let (slug, stype) = row?;
    let s = slug.as_deref().unwrap_or("");
    let normalized = if s.is_empty() {
        stype.as_deref().unwrap_or("")
    } else {
        s
    };
    let service =
        crate::services::agentic_service_pipeline::ServiceType::from_normalized(normalized);
    let is_clipping = service == crate::services::agentic_service_pipeline::ServiceType::Clipping
        || stype.as_deref() == Some("clipping");

    // Landing/education must render their own timeline. `auto_generate_video`
    // and `generate_long_form_video` spawn a nested agent; in production they
    // burned 12+ hours across two sample-pack workflows and never returned.
    let is_direct_render = matches!(
        service,
        crate::services::agentic_service_pipeline::ServiceType::LandingPage
            | crate::services::agentic_service_pipeline::ServiceType::Education
    );
    let is_delegating = matches!(
        tool_name,
        "auto_generate_video" | "generate_long_form_video" | "run_director"
    );
    if is_direct_render && is_delegating {
        tracing::warn!(
            "🚫 tool '{}' denied in {} workflow {} (render directly)",
            tool_name,
            service.as_str(),
            wid
        );
        return Some(format!(
            r#"{{"error":"Tool '{tool_name}' is disabled for {} renders — it delegates to a nested agent and has hung for hours. Call hyperframes_render directly, and for narration use generate_narration then add_audio."}}"#,
            service.as_str()
        ));
    }

    if !is_clipping {
        return None;
    }
    tracing::warn!(
        "🚫 tool '{}' denied in clipping workflow {} (use generate_clip_compilation)",
        tool_name,
        wid
    );
    Some(format!(
        r#"{{"error":"Tool '{tool_name}' is disabled for clipping renders — 3D/animation generation cannot clip source video. Call generate_clip_compilation with the source URL instead."}}"#,
    ))
}

/// Restore the signed capture URL when the model copied only the object path.
///
/// The capture manifest stores signed B2 URLs (the query string is what makes
/// the private object readable). Models routinely copy the path and drop the
/// `?x-id=...&X-Amz-...` suffix, which makes the image 403 and then trips the
/// exact-URL gate. Replace any prefix/base form of a capture URL with the exact
/// signed URL before the gate and the renderer see it.
async fn hf_rewrite_capture_urls(html: String, ctx: &ToolExecutionContext) -> String {
    let Some(wid) = ctx.workflow_id else {
        return html;
    };
    let capture_manifest: Option<String> = sqlx::query_scalar(
        "SELECT content FROM workflow_artifacts \
         WHERE workflow_id = $1 AND stage = 'capture' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    let urls: Vec<String> = capture_manifest
        .as_deref()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
        .and_then(|v| v.get("urls").and_then(|u| u.as_array()).cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|u| u.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut out = html;
    for full in urls {
        let base = full.split('?').next().unwrap_or(&full);
        if base.is_empty() {
            continue;
        }
        // Match the base plus any existing (possibly escaped) query string and
        // replace the whole thing with the one signed URL. This avoids both the
        // unsigned-URL 403 and duplicated `?query` when the model already
        // copied most of the signature.
        let pattern = format!(r#"{}{}[^\s"'<>)]*"#, regex::escape(base), "");
        if let Ok(re) = regex::Regex::new(&pattern) {
            out = re.replace_all(&out, full.as_str()).to_string();
        } else if out.contains(base) {
            out = out.replace(base, &full);
        }
    }
    out
}

/// Landing-page samples must show the prospect's actual product, not just
/// typography or a particle field. Capture is a real tool that uploads site
/// screenshots to cloud storage; when the model skips it, the render is
/// rejected here instead of producing a beautiful but irrelevant text card.
async fn landing_page_media_gate(html: &str, ctx: &ToolExecutionContext) -> Option<String> {
    let wid = ctx.workflow_id?;
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT metadata->>'service_slug', metadata->>'service_type' \
         FROM app_workflows WHERE id = $1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    let (slug, stype) = row?;
    let normalized = slug
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(stype.as_deref())
        .unwrap_or("");
    if normalized.is_empty() {
        return None;
    }
    if crate::services::agentic_service_pipeline::ServiceType::from_normalized(normalized)
        != crate::services::agentic_service_pipeline::ServiceType::LandingPage
    {
        return None;
    }
    let lower = html.to_ascii_lowercase();
    if lower.contains("data:image")
        || lower.contains("data:video")
        || lower.contains("data:audio")
        || lower.contains("src=\"data:")
        || lower.contains("src='data:")
    {
        return Some(
            "❌ hyperframes_render REJECTED: data URIs are not allowed. Call hyperframes_capture(url) and use the returned cloud image URLs in the composition."
                .to_string(),
        );
    }
    let has_img = lower.contains("<img") || lower.contains("<video") || lower.contains("<image");
    // `background:` plus any `url(` matched the Google Fonts @import and let a
    // typography-only composition through. Require a url() inside the same
    // background declaration, which is what an actual hero/product image uses.
    let has_bg = regex::Regex::new(r#"(?i)background(?:-image)?\s*:\s*[^;{}]*url\("#)
        .map(|re| re.is_match(&lower))
        .unwrap_or(false);
    if !has_img && !has_bg {
        return Some(
            "❌ hyperframes_render REJECTED: landing-page samples must include the prospect's real hero or product screenshot. Call hyperframes_capture(\"<prospect url>\") first, then use one of the returned cloud image URLs in an <img> or CSS background. A typography-only or particles-only composition is not acceptable for this service. Rebuild with the product visual and call hyperframes_render again."
                .to_string(),
        );
    }

    // Require one of the exact cloud URLs that hyperframes_capture uploaded.
    // This rejects stock/Pexels-only and text-only compositions: the sample
    // must show the prospect's own product, not a generic visual.
    let capture_manifest: Option<String> = sqlx::query_scalar(
        "SELECT content FROM workflow_artifacts          WHERE workflow_id = $1 AND stage = 'capture'          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    let capture_urls: Vec<String> = capture_manifest
        .as_deref()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
        .and_then(|v| v.get("urls").and_then(|u| u.as_array()).cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|u| u.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if capture_urls.is_empty() {
        return Some(
            "❌ hyperframes_render REJECTED: no site capture is on record for this sample. Call hyperframes_capture(\"<prospect url>\") first, then use one of the returned cloud image URLs in an <img> or CSS background. Do not use stock or generated imagery for a landing-page product sample."
                .to_string(),
        );
    }
    let unescaped = html.replace("&amp;", "&");
    if !capture_urls.iter().any(|u| unescaped.contains(u)) {
        return Some(
            "❌ hyperframes_render REJECTED: use one of the exact cloud image URLs returned by hyperframes_capture in the composition's <img> or CSS background. Stock imagery, a different URL, or a text-only layout is not acceptable for a landing-page product sample."
                .to_string(),
        );
    }
    None
}

/// Blender is only usable on a GPU-backed deployment. The CPU media node has
/// the renderer installed, so reachability is not the right signal; this is an
/// explicit owner switch. Default: off.
fn blender_tools_enabled() -> bool {
    std::env::var("BLENDER_TOOLS_ENABLED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

async fn start_tool_execution_node(
    tool_name: &str,
    args: Value,
    ctx: &ToolExecutionContext,
) -> Option<ToolExecutionNodeStart> {
    let workflow_id = ctx.workflow_id?;
    let tool_policy = crate::tool_registry::ToolRegistry::durable_policy_for_tool(tool_name);
    if !tool_policy.requires_durable_node() {
        return None;
    }

    let runtime = crate::services::WorkflowRuntime::new(ctx.app_state.db_pool.clone());
    let args_hash = stable_value_hash(&args);
    let node_key = format!(
        "tool_exec_{}_{}",
        sanitize_tool_node_key(tool_name),
        args_hash
    );

    let node = runtime
        .ensure_node(
            workflow_id,
            &node_key,
            "durable_tool_executor_call",
            json!({
                "tool_name": tool_name,
                "session_id": &ctx.session_id,
                "user_id": ctx.user_id,
                "args": args,
                "durable_policy": tool_policy.as_str(),
                "requires_durable_node": true,
                "timeout_hint_seconds": tool_policy.timeout_hint_seconds(),
            }),
            tool_policy.max_attempts(),
        )
        .await
        .ok()?;

    if node.status == "completed" {
        let cached_result = node
            .output
            .get("result")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .or_else(|| {
                node.output
                    .get("result_preview")
                    .and_then(|value| value.as_str())
                    .map(|preview| {
                        format!(
                            "Tool '{}' already completed in this workflow. Cached preview: {}",
                            tool_name, preview
                        )
                    })
            })
            .unwrap_or_else(|| {
                format!(
                    "Tool '{}' already completed in this durable workflow node. No stored result payload was available, so I will not start a duplicate execution.",
                    tool_name
                )
            });

        return Some(ToolExecutionNodeStart {
            node_key,
            cached_result: Some(cached_result),
        });
    }

    if node.status == "running" || node.status == "waiting" {
        return Some(ToolExecutionNodeStart {
            node_key,
            cached_result: Some(format!(
                "Tool '{}' is already {} in this durable workflow node. I will wait for the persisted workflow progress instead of starting a duplicate execution.",
                tool_name, node.status
            )),
        });
    }

    if node.status == "failed" && node.attempt_count >= node.max_attempts {
        let error_message = node.error_message.unwrap_or_else(|| {
            format!(
                "Tool '{}' failed after {}/{} attempt(s).",
                tool_name, node.attempt_count, node.max_attempts
            )
        });
        return Some(ToolExecutionNodeStart {
            node_key,
            cached_result: Some(format!(
                "Tool '{}' is blocked because its durable workflow node exhausted retries: {}",
                tool_name, error_message
            )),
        });
    }

    let _ = runtime
        .start_node(
            workflow_id,
            &node_key,
            &format!("Executing tool '{}'.", tool_name),
            json!({
                "tool_name": tool_name,
                "session_id": &ctx.session_id,
                "durable_policy": tool_policy.as_str(),
                "timeout_hint_seconds": tool_policy.timeout_hint_seconds(),
            }),
        )
        .await;

    Some(ToolExecutionNodeStart {
        node_key,
        cached_result: None,
    })
}

async fn finish_tool_execution_node(
    node_key: Option<&str>,
    tool_name: &str,
    result: &str,
    ctx: &ToolExecutionContext,
) {
    let (Some(workflow_id), Some(node_key)) = (ctx.workflow_id, node_key) else {
        return;
    };
    let runtime = crate::services::WorkflowRuntime::new(ctx.app_state.db_pool.clone());
    let failed = result.starts_with("❌")
        || result.starts_with("Error")
        || result.to_ascii_lowercase().contains("failed");
    if failed {
        let _ = runtime
            .fail_node(
                workflow_id,
                node_key,
                &format!("Tool '{}' reported failure", tool_name),
                json!({
                    "tool_name": tool_name,
                    "result": result.chars().take(8_000).collect::<String>(),
                    "result_preview": result.chars().take(500).collect::<String>(),
                }),
            )
            .await;
    } else {
        let _ = runtime
            .complete_node(
                workflow_id,
                node_key,
                json!({
                    "tool_name": tool_name,
                    "result": result.chars().take(8_000).collect::<String>(),
                    "result_preview": result.chars().take(500).collect::<String>(),
                }),
                &format!("Tool '{}' completed.", tool_name),
            )
            .await;
    }
}

fn sanitize_tool_node_key(value: &str) -> String {
    let mut sanitized = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    while sanitized.contains("__") {
        sanitized = sanitized.replace("__", "_");
    }
    sanitized = sanitized.trim_matches('_').to_string();
    if sanitized.is_empty() {
        "tool".to_string()
    } else {
        sanitized.chars().take(64).collect()
    }
}

fn stable_value_hash(value: &Value) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let serialized = canonical_json_string(value);
    let mut hasher = DefaultHasher::new();
    serialized.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort();
            let body = keys
                .into_iter()
                .map(|key| {
                    let encoded_key =
                        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{}\"", key));
                    let encoded_value = map
                        .get(key)
                        .map(canonical_json_string)
                        .unwrap_or_else(|| "null".to_string());
                    format!("{encoded_key}:{encoded_value}")
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
        Value::Array(items) => {
            let body = items
                .iter()
                .map(canonical_json_string)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{body}]")
        }
        _ => serde_json::to_string(value).unwrap_or_else(|_| value.to_string()),
    }
}

async fn persist_tool_output(
    tool_name: &str,
    output_path: &str,
    operation_params: Option<String>,
    result_message: &str,
    ctx: &ToolExecutionContext,
) {
    let Some(user_id) = ctx.user_id else {
        tracing::debug!(
            "Skipping output persistence for tool {} because user_id is missing",
            tool_name
        );
        return;
    };

    let normalized_output_path = ensure_outputs_directory(output_path);
    if !Path::new(&normalized_output_path).exists() {
        tracing::debug!(
            "Skipping output persistence for tool {} because file does not exist at {}",
            tool_name,
            normalized_output_path
        );
        return;
    }

    // Check for MCP marker file — if MCP wrote the output directly to R2, the cloud URL is in the marker
    let r2_url = crate::utils::read_marker_file(&normalized_output_path);

    let session_db_id = match get_session_db_id(&ctx.session_id, &ctx.app_state).await {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(
                "Failed to resolve session DB id for tool output persistence (session {}): {}",
                ctx.session_id,
                error
            );
            return;
        }
    };

    let mime_type = infer_output_mime_type(&normalized_output_path);
    let source_key = format!("{}:{}", ctx.session_id, normalized_output_path);
    let review_prompt = operation_params
        .clone()
        .unwrap_or_else(|| result_message.to_string());
    let review = crate::render_review::review_render(
        &ctx.app_state,
        &normalized_output_path,
        &review_prompt,
        tool_name,
        None,
    )
    .await;

    if mime_type.starts_with("video/") {
        match crate::services::output_video::OutputVideoService::save_output_video(
            &ctx.app_state.db_pool,
            session_db_id,
            user_id,
            Some(&ctx.session_id),
            None,
            &normalized_output_path,
            r2_url.clone(),
            tool_name,
            operation_params.as_deref(),
            tool_name,
            Some(result_message),
        )
        .await
        {
            Ok(video) => {
                crate::services::output_video::OutputVideoService::store_review_artifact_for_output(
                    &ctx.app_state,
                    &video,
                    Some(&ctx.session_id),
                )
                .await;

                tracing::info!(
                    "Persisted chat output video {} for tool {} in session {}",
                    video.id,
                    tool_name,
                    ctx.session_id
                );
            }
            Err(error) => {
                tracing::warn!(
                    "Failed to persist chat output for tool {} in session {}: {}",
                    tool_name,
                    ctx.session_id,
                    error
                );
            }
        }
    } else {
        let file_size = std::fs::metadata(&normalized_output_path)
            .ok()
            .map(|meta| meta.len() as i64);
        if let Err(error) = crate::services::GeneratedArtifactService::register_local_artifact(
            &ctx.app_state.db_pool,
            Some(&ctx.session_id),
            None,
            infer_artifact_kind(&mime_type),
            &normalized_output_path,
            Some(&mime_type),
            file_size,
            "tool_outputs",
            &source_key,
        )
        .await
        {
            tracing::warn!(
                "Failed to register local artifact for tool {} in session {}: {}",
                tool_name,
                ctx.session_id,
                error
            );
        }
    }

    let artifact = crate::services::media_review::MediaReviewArtifact {
        review_id: format!(
            "tool-output-{}-{}",
            ctx.session_id,
            crate::services::GeneratedArtifactService::legacy_file_id(&normalized_output_path)
        ),
        asset_kind: infer_artifact_kind(&mime_type).to_string(),
        source_type: format!("tool_output:{tool_name}"),
        service_slug: None,
        owner_user_id: Some(user_id),
        output_url: Some(
            r2_url
                .clone()
                .unwrap_or_else(|| normalized_output_path.clone()),
        ),
        source_url: None,
        prompt: Some(review_prompt),
        title: Path::new(&normalized_output_path)
            .file_name()
            .and_then(|value| value.to_str())
            .map(|value| value.to_string()),
        company: None,
        review_status: if review.pass {
            "passed".to_string()
        } else {
            "warning".to_string()
        },
        qa_score: Some(review.score),
        qa_feedback: Some(review.feedback.clone()),
        narration_text: None,
        visual_direction: None,
        transcript_excerpt: Some(format!("Session DB ID: {}", session_db_id)),
        tags: vec![tool_name.to_string(), mime_type.clone()],
    };

    if let Err(error) =
        crate::services::media_review::MediaReviewService::store_artifact(&ctx.app_state, artifact)
            .await
    {
        tracing::warn!(
            "Failed to store media review artifact for tool {} in session {}: {}",
            tool_name,
            ctx.session_id,
            error
        );
    }
}

/// Upload a Pexels download to cloud storage (best-effort, non-fatal)
async fn upload_pexels_download_to_cloud(local_path: &str, ctx: &ToolExecutionContext) {
    let path = std::path::Path::new(local_path);
    if !path.exists() {
        return;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pexels_download");
    let content_type = if file_name.ends_with(".mp4") || file_name.ends_with(".webm") {
        "video/mp4"
    } else if file_name.ends_with(".jpg") || file_name.ends_with(".jpeg") {
        "image/jpeg"
    } else if file_name.ends_with(".png") {
        "image/png"
    } else {
        "application/octet-stream"
    };
    match crate::cloud_storage::upload_local_file_to_cloud(
        local_path,
        content_type,
        ctx.user_id.unwrap_or(0),
        &ctx.session_id,
        ctx.workflow_id,
        &ctx.app_state,
    )
    .await
    {
        Ok(url) => tracing::info!("Pexels download uploaded to cloud: {url}"),
        Err(e) => tracing::warn!("Failed to upload Pexels download to cloud: {e}"),
    }
}

fn infer_output_mime_type(file_path: &str) -> String {
    match Path::new(file_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/avi",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("aac") => "audio/aac",
        Some("flac") => "audio/flac",
        Some("ogg") => "audio/ogg",
        Some("m4a") => "audio/mp4",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn infer_artifact_kind(mime_type: &str) -> &'static str {
    if mime_type.starts_with("video/") {
        "output_video"
    } else if mime_type.starts_with("image/") {
        "generated_image"
    } else if mime_type.starts_with("audio/") {
        "generated_audio"
    } else {
        "generated_file"
    }
}

fn extract_output_path_from_result_message(result: &str) -> Option<String> {
    let start = result.find("outputs/")?;
    let tail = &result[start..];
    let end = tail
        .find(|c: char| c.is_whitespace() || c == ')' || c == ']' || c == '"' || c == '\'')
        .unwrap_or(tail.len());
    Some(tail[..end].to_string())
}

async fn finalize_special_tool_result_value(
    tool_name: &str,
    args: &Value,
    result: String,
    ctx: &ToolExecutionContext,
) -> String {
    if !result.starts_with("❌") && !result.starts_with("Error") {
        let output_path = extract_output_path_from_args(args)
            .or_else(|| extract_output_path_from_result_message(&result));
        if let Some(output_path) = output_path {
            persist_tool_output(
                tool_name,
                &output_path,
                serde_json::to_string(args).ok(),
                &result,
                ctx,
            )
            .await;

            // Upload to R2 immediately so no media stays on disk
            if let Some(cloud_url) = upload_tool_output_to_cloud(&output_path, ctx).await {
                return format!("{}\n📤 Cloud URL: {}", result.trim(), cloud_url);
            }
        }
    }
    result
}

/// After a tool creates a local file, upload it to R2 and return the cloud URL.
/// The local file is kept for pipeline QA review and cleaned up by the pipeline afterwards.
async fn upload_tool_output_to_cloud(
    local_path: &str,
    ctx: &ToolExecutionContext,
) -> Option<String> {
    if !std::path::Path::new(local_path).exists() {
        tracing::debug!(
            "upload_tool_output_to_cloud: skipping non-existent file {}",
            local_path
        );
        return None;
    }
    let file_name = std::path::Path::new(local_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");

    let content_type = if file_name.ends_with(".mp4")
        || file_name.ends_with(".webm")
        || file_name.ends_with(".mov")
    {
        "video/mp4"
    } else if file_name.ends_with(".png") {
        "image/png"
    } else if file_name.ends_with(".jpg") || file_name.ends_with(".jpeg") {
        "image/jpeg"
    } else if file_name.ends_with(".mp3")
        || file_name.ends_with(".wav")
        || file_name.ends_with(".aac")
    {
        "audio/mpeg"
    } else if file_name.ends_with(".gif") {
        "image/gif"
    } else {
        "application/octet-stream"
    };

    match crate::cloud_storage::upload_local_file_to_cloud(
        local_path,
        content_type,
        ctx.user_id.unwrap_or(0),
        &ctx.session_id,
        ctx.workflow_id,
        &ctx.app_state,
    )
    .await
    {
        Ok(url) => {
            tracing::info!(local_path, cloud_url = %url, "upload_tool_output_to_cloud: uploaded to R2");
            Some(url)
        }
        Err(e) => {
            tracing::warn!(local_path, error = %e, "upload_tool_output_to_cloud: failed");
            None
        }
    }
}

async fn finalize_special_tool_result_gemini(
    tool_name: &str,
    args: &HashMap<String, Value>,
    result: String,
    ctx: &ToolExecutionContext,
) -> String {
    if !result.starts_with("❌") && !result.starts_with("Error") {
        let output_path = extract_output_path_from_gemini_args(args)
            .or_else(|| extract_output_path_from_result_message(&result));
        if let Some(output_path) = output_path {
            persist_tool_output(
                tool_name,
                &output_path,
                serde_json::to_string(args).ok(),
                &result,
                ctx,
            )
            .await;

            // Upload to R2 immediately so no media stays on disk
            if let Some(cloud_url) = upload_tool_output_to_cloud(&output_path, ctx).await {
                return format!("{}\n📤 Cloud URL: {}", result.trim(), cloud_url);
            }
        }
    }
    result
}

/// Execute a tool with full context - saves outputs to DB and vectorizes them
// ── Deterministic tool orchestrator ──────────────────────────────────────────
// The model is free to be creative, but it cannot skip the mechanical steps
// that produce a valid video. State advances only when a tool result proves
// the current step completed. This is a code-level control plane, not advice
// in a prompt (see AWS/Azure/Codex orchestration guidance).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrchestratorStep {
    // Narrative video services (landing_page, education, pitch/explainer types).
    Script,
    Narration,
    Render,
    Mux,
    Review,
    Final,
    // Clipping services (youtube / twitch / kick auto clipper). These do NOT
    // generate narration or HyperFrames visuals: the compile tool handles the
    // platform-specific edit (kick_style: 9:16, logo, real captions, outro).
    ClipAnalyze,
    ClipCompile,
    ClipReview,
    ClipFinal,
}

impl OrchestratorStep {
    fn as_str(self) -> &'static str {
        match self {
            Self::Script => "script",
            Self::Narration => "narration",
            Self::Render => "render",
            Self::Mux => "mux",
            Self::Review => "review",
            Self::Final => "final",
            Self::ClipAnalyze => "clip_analyze",
            Self::ClipCompile => "clip_compile",
            Self::ClipReview => "clip_review",
            Self::ClipFinal => "clip_final",
        }
    }
    fn next_required(self) -> &'static str {
        match self {
            Self::Script => "generate_video_script",
            Self::Narration => "generate_narration",
            Self::Render => "hyperframes_render",
            Self::Mux => "add_audio",
            Self::Review | Self::ClipReview => "review_video",
            Self::Final | Self::ClipFinal => "submit_final_answer",
            Self::ClipAnalyze => "analyze_video / view_video",
            Self::ClipCompile => "generate_clip_compilation",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrchestratorMode {
    Narrative,
    Clipping,
    Other,
}

async fn orchestrator_mode(ctx: &ToolExecutionContext) -> OrchestratorMode {
    let Some(wid) = ctx.workflow_id else {
        return OrchestratorMode::Other;
    };
    let workflow_type: Option<String> =
        sqlx::query_scalar("SELECT workflow_type FROM app_workflows WHERE id = $1")
            .bind(wid)
            .fetch_optional(&ctx.app_state.db_pool)
            .await
            .ok()
            .flatten();
    match workflow_type.as_deref() {
        Some(w) if w.contains("clip") => OrchestratorMode::Clipping,
        Some("agentic_thumbnails") | Some("agentic_voice_audio") | None => OrchestratorMode::Other,
        Some(_) => OrchestratorMode::Narrative,
    }
}

// Orchestrator state lives in app_workflow_events (not in process memory), so
// it survives multiple API instances and worker restarts. A new pipeline
// attempt ("Attempt N of 5") resets the step to the mode's initial value.
async fn orchestrator_step(ctx: &ToolExecutionContext) -> OrchestratorStep {
    let mode = orchestrator_mode(ctx).await;
    let initial = match mode {
        OrchestratorMode::Narrative => OrchestratorStep::Script,
        OrchestratorMode::Clipping => OrchestratorStep::ClipAnalyze,
        OrchestratorMode::Other => return OrchestratorStep::Final,
    };
    let Some(wid) = ctx.workflow_id else {
        return initial;
    };
    let latest: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(details->>'to', '') FROM app_workflow_events
          WHERE workflow_id = $1
            AND event_type = 'orchestrator_step'
            AND created_at > COALESCE(
                (SELECT max(created_at) FROM app_workflow_events
                  WHERE workflow_id = $1 AND message LIKE 'Attempt % of %'),
                '1970-01-01'::timestamptz)
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    match latest.as_deref() {
        Some("script") => OrchestratorStep::Script,
        Some("narration") => OrchestratorStep::Narration,
        Some("render") => OrchestratorStep::Render,
        Some("mux") => OrchestratorStep::Mux,
        Some("review") => OrchestratorStep::Review,
        Some("final") => OrchestratorStep::Final,
        Some("clip_analyze") => OrchestratorStep::ClipAnalyze,
        Some("clip_compile") => OrchestratorStep::ClipCompile,
        Some("clip_review") => OrchestratorStep::ClipReview,
        Some("clip_final") => OrchestratorStep::ClipFinal,
        _ => initial,
    }
}

/// Count how many times `tool` has been called since the last orchestrator
/// step transition. Used to stop the registry from becoming an infinite
/// catalog/add_block loop at the render step.
async fn tool_calls_since_last_step(ctx: &ToolExecutionContext, tool: &str) -> i64 {
    let Some(wid) = ctx.workflow_id else {
        return 0;
    };
    sqlx::query_scalar(
        "SELECT count(*) FROM app_workflow_events
          WHERE workflow_id = $1
            AND event_type = 'tool_trace'
            AND message LIKE $2
            AND created_at > COALESCE(
                (SELECT max(created_at) FROM app_workflow_events
                  WHERE workflow_id = $1 AND event_type = 'orchestrator_step'),
                '1970-01-01'::timestamptz)",
    )
    .bind(wid)
    .bind(format!("tool {tool} %"))
    .fetch_one(&ctx.app_state.db_pool)
    .await
    .unwrap_or(0)
}

/// Block only tools whose position in the required sequence is mandatory.
/// Research, skill and utility tools remain available in every step.
async fn orchestrator_gate(name: &str, ctx: &ToolExecutionContext) -> Option<String> {
    let mode = orchestrator_mode(ctx).await;
    if mode == OrchestratorMode::Other {
        return None;
    }
    let step = orchestrator_step(ctx).await;
    let (catalog_calls, add_block_calls) = if mode == OrchestratorMode::Narrative {
        (
            tool_calls_since_last_step(ctx, "hyperframes_catalog").await,
            tool_calls_since_last_step(ctx, "hyperframes_add_block").await,
        )
    } else {
        (0, 0)
    };
    // The registry is a source of inspiration, not the composition itself.
    // Once the render step is reached, allow a small budget and then force the
    // model to write and render. Without this the model can spend the whole
    // workflow adding blocks and never submit a video.
    if mode == OrchestratorMode::Narrative
        && step == OrchestratorStep::Render
        && matches!(name, "hyperframes_catalog" | "hyperframes_add_block")
        && (catalog_calls >= 2 || add_block_calls >= 1)
    {
        return Some(format!(
            "🎼 ORCHESTRATOR (narrative mode): registry budget exhausted (catalog {} calls, add_block {} calls). \
             STOP searching/adding blocks. Write the composition HTML now and call hyperframes_render. \
             The render gate requires a real hyperframes_capture cloud URL in an <img>/<video>/background; \
             if it says no capture is on record, call hyperframes_capture first.",
            catalog_calls, add_block_calls
        ));
    }
    let blocked = match mode {
        OrchestratorMode::Narrative => match name {
            "generate_video_script" => step != OrchestratorStep::Script,
            "generate_narration" => step != OrchestratorStep::Narration,
            "hyperframes_catalog" => step != OrchestratorStep::Render,
            "hyperframes_add_block" => step != OrchestratorStep::Render,
            "hyperframes_render" => !matches!(
                step,
                OrchestratorStep::Render | OrchestratorStep::Mux | OrchestratorStep::Review
            ),
            "add_audio" => !matches!(step, OrchestratorStep::Mux | OrchestratorStep::Review),
            "review_video" => step != OrchestratorStep::Review,
            "submit_final_answer" => step != OrchestratorStep::Final,
            // Clipping-only tool must not be used on narrative services.
            "generate_clip_compilation" => true,
            _ => false,
        },
        OrchestratorMode::Clipping => match name {
            // Clipping services edit existing footage — they never synthesize
            // narration or render HyperFrames HTML.
            "generate_narration" | "hyperframes_render" | "add_audio" => true,
            "generate_clip_compilation" => !matches!(
                step,
                OrchestratorStep::ClipAnalyze | OrchestratorStep::ClipCompile
            ),
            "review_video" => step != OrchestratorStep::ClipReview,
            "submit_final_answer" => step != OrchestratorStep::ClipFinal,
            _ => false,
        },
        OrchestratorMode::Other => false,
    };
    if blocked {
        return Some(format!(
            "🎼 ORCHESTRATOR ({} mode): current required step is '{}' (call {}). Tool '{}' is not valid here. \
             Complete '{}' before trying to finish.",
            match mode {
                OrchestratorMode::Narrative => "narrative",
                OrchestratorMode::Clipping => "clipping",
                OrchestratorMode::Other => "free",
            },
            step.as_str(),
            step.next_required(),
            name,
            step.next_required()
        ));
    }
    None
}

/// The single tool the model must call next, or `None` for free-form modes.
/// The agent loops use this when the model answers in prose: instead of a
/// generic "call a tool" nudge, they name the exact step the orchestrator is
/// waiting on. This is what keeps a long render step from ending as prose.
pub async fn orchestrator_required_action(ctx: &ToolExecutionContext) -> Option<String> {
    let mode = orchestrator_mode(ctx).await;
    if mode == OrchestratorMode::Other {
        return None;
    }
    let step = orchestrator_step(ctx).await;
    let mode_name = match mode {
        OrchestratorMode::Narrative => "narrative",
        OrchestratorMode::Clipping => "clipping",
        OrchestratorMode::Other => "free",
    };
    let extra = match (mode, step) {
        (OrchestratorMode::Narrative, OrchestratorStep::Render) => {
            " The render gate requires a real hyperframes_capture cloud URL in an \
             <img>/<video>/background; if it says no capture is on record, call \
             hyperframes_capture first. Do NOT call hyperframes_catalog or \
             hyperframes_add_block again."
        }
        (OrchestratorMode::Narrative, OrchestratorStep::Mux) => {
            " Use add_audio(input_file=<render.mp4>, audio_file=<narration.mp3>, \
             output_file=<output.mp4>) to mux the narration into the rendered video."
        }
        _ => "",
    };
    Some(format!(
        "🎼 ORCHESTRATOR ({mode_name} mode): the workflow is at step '{}'. \
         Your next response MUST be a tool call to {} — not prose.{}",
        step.as_str(),
        step.next_required(),
        extra
    ))
}

fn tool_succeeded(result: &str) -> bool {
    let trimmed = result.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    !trimmed.starts_with('❌')
        && !trimmed.contains("REJECTED")
        && !trimmed.contains("reported failure")
        && !lower.starts_with("failed:")
        && !lower.starts_with("add_audio failed")
        && !lower.starts_with("hyperframes_render failed")
        && !lower.starts_with("generate_narration failed")
        && !lower.starts_with("generate_video_script failed")
        && !lower.starts_with("review_video failed")
}

async fn orchestrator_record(name: &str, result: &str, ctx: &ToolExecutionContext) {
    let mode = orchestrator_mode(ctx).await;
    if mode == OrchestratorMode::Other {
        return;
    }
    let current = orchestrator_step(ctx).await;
    let next = match mode {
        OrchestratorMode::Narrative => match name {
            "generate_video_script"
                if tool_succeeded(result) && current == OrchestratorStep::Script =>
            {
                Some(OrchestratorStep::Narration)
            }
            "generate_narration" if tool_succeeded(result) => Some(OrchestratorStep::Render),
            "hyperframes_render"
                if tool_succeeded(result) && current == OrchestratorStep::Render =>
            {
                Some(OrchestratorStep::Mux)
            }
            "add_audio" if tool_succeeded(result) && current == OrchestratorStep::Mux => {
                Some(OrchestratorStep::Review)
            }
            "review_video" => {
                if tool_succeeded(result) || result.contains("Review unavailable") {
                    if current == OrchestratorStep::Review {
                        Some(OrchestratorStep::Final)
                    } else {
                        None
                    }
                } else {
                    Some(OrchestratorStep::Render)
                }
            }
            _ => None,
        },
        OrchestratorMode::Clipping => match name {
            // The compile tool already performs the platform-specific edit:
            // kick_style / twitch 9:16, logo watermark, real captions, outro.
            "generate_clip_compilation" if tool_succeeded(result) => {
                Some(OrchestratorStep::ClipReview)
            }
            "review_video" => {
                if tool_succeeded(result) || result.contains("Review unavailable") {
                    if current == OrchestratorStep::ClipReview {
                        Some(OrchestratorStep::ClipFinal)
                    } else {
                        None
                    }
                } else {
                    Some(OrchestratorStep::ClipCompile)
                }
            }
            _ => None,
        },
        OrchestratorMode::Other => None,
    };
    if let Some(next) = next {
        if let Some(wid) = ctx.workflow_id {
            let _ = sqlx::query(
                "INSERT INTO app_workflow_events (workflow_id, event_type, message, details)
                 VALUES ($1, 'orchestrator_step', $2, $3)",
            )
            .bind(wid)
            .bind(format!("Orchestrator step: {} → {}", current.as_str(), next.as_str()))
            .bind(serde_json::json!({"from": current.as_str(), "to": next.as_str(), "trigger_tool": name}))
            .execute(&ctx.app_state.db_pool)
            .await;
        }
    }
}

/// Skills loaded during the current workflow. `hyperframes_render` refuses
/// to run until the HyperFrames core skill has been read, so the contract is
/// enforced rather than merely suggested in a very long prompt.
static LOADED_SKILLS: LazyLock<Mutex<HashMap<uuid::Uuid, std::collections::HashSet<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn mark_skill_loaded(workflow_id: Option<uuid::Uuid>, id: &str) {
    if let (Some(wid), Ok(mut map)) = (workflow_id, LOADED_SKILLS.lock()) {
        map.entry(wid)
            .or_insert_with(std::collections::HashSet::new)
            .insert(id.to_string());
    }
}

fn core_skill_loaded(workflow_id: Option<uuid::Uuid>) -> bool {
    match (workflow_id, LOADED_SKILLS.lock()) {
        (Some(wid), Ok(map)) => map
            .get(&wid)
            .map(|skills| skills.contains("hyperframes-core"))
            .unwrap_or(false),
        _ => false,
    }
}

/// Shared handler for the skill meta-tools (progressive disclosure).
async fn execute_skill_tool(
    name: &str,
    args: &Value,
    ctx: &ToolExecutionContext,
) -> Option<String> {
    match name {
        "hyperframes_catalog" => {
            let hf = match ctx.app_state.hyperframes_client.as_ref() {
                Some(client) => client,
                None => return Some("❌ HyperFrames client not configured".to_string()),
            };
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let kind = args.get("type").and_then(|v| v.as_str());
            let tag = args.get("tag").and_then(|v| v.as_str());
            match hf.catalog(query, kind, tag).await {
                Ok(value) => {
                    let mut out =
                        String::from("HyperFrames registry results (query in English):\n");
                    let tier = value
                        .get("result")
                        .and_then(|r| r.get("tier"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    out.push_str(&format!("tier: {tier}\n"));
                    let results = value
                        .get("result")
                        .and_then(|r| r.get("results"))
                        .and_then(|v| v.as_array());
                    if let Some(results) = results {
                        for item in results.iter().take(12) {
                            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                            let description = item
                                .get("description")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            out.push_str(&format!(
                                "- {name} — {title}: {}\n",
                                description.chars().take(180).collect::<String>()
                            ));
                        }
                    }
                    if out.lines().count() <= 2 {
                        out.push_str(&value.get("output").and_then(|v| v.as_str()).unwrap_or(""));
                    }
                    out.push_str(
                        "\nPick a named item and use it in your composition's TECHNIQUE slot; do not hand-author the effect.",
                    );
                    Some(out)
                }
                Err(error) => Some(format!("❌ {error}")),
            }
        }
        "hyperframes_add_block" => {
            let hf = match ctx.app_state.hyperframes_client.as_ref() {
                Some(client) => client,
                None => return Some("❌ HyperFrames client not configured".to_string()),
            };
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match hf.add_block(name).await {
                Ok(value) => {
                    let mut out =
                        format!("Installed registry item '{name}'. Adapt these sources:\n");
                    if let Some(files) = value.get("files").and_then(|v| v.as_array()) {
                        // The full block source is large; feeding every file back
                        // bloats the context and makes the model keep adding
                        // blocks instead of composing. Give it the essentials.
                        for file in files.iter().take(3) {
                            let file_name = file
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("block.html");
                            let text = file.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            let text: String = text.chars().take(1800).collect();
                            out.push_str(&format!("\n--- {file_name} ---\n{text}\n"));
                        }
                    }
                    if out.lines().count() <= 1 {
                        out.push_str(value.get("output").and_then(|v| v.as_str()).unwrap_or(""));
                    }
                    out.push_str(
                        "\nSTOP: do not call hyperframes_add_block again. Adapt the block \
                         into your own composition and call hyperframes_render.",
                    );
                    Some(out)
                }
                Err(error) => Some(format!("❌ {error}")),
            }
        }
        "hyperframes_capture" => {
            let hf = match ctx.app_state.hyperframes_client.as_ref() {
                Some(client) => client,
                None => return Some("❌ HyperFrames client not configured".to_string()),
            };
            let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
            match hf.capture(url).await {
                Ok(value) => {
                    let mut out = format!("Real site capture for {url}:\n");
                    out.push_str(
                        &value
                            .get("output")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .chars()
                            .take(1500)
                            .collect::<String>(),
                    );
                    out.push_str("\nCloud assets:\n");
                    let mut uploaded = 0;
                    let mut cloud_urls: Vec<String> = Vec::new();
                    if let Some(files) = value.get("files").and_then(|v| v.as_array()) {
                        for file in files.iter().take(8) {
                            let name = file
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("capture");
                            let data = file.get("data").and_then(|v| v.as_str()).unwrap_or("");
                            let bytes = match BASE64_STANDARD.decode(data) {
                                Ok(bytes) if bytes.len() > 1_000 && bytes.len() < 3_000_000 => {
                                    bytes
                                }
                                _ => continue,
                            };
                            let base = std::path::Path::new(name)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("capture.png");
                            let safe: String = base
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'
                                    {
                                        c
                                    } else {
                                        '_'
                                    }
                                })
                                .collect();
                            let temp = std::env::temp_dir().join(format!(
                                "hf_capture_{}_{}",
                                uuid::Uuid::new_v4(),
                                safe
                            ));
                            let temp_str = temp.to_string_lossy().to_string();
                            if std::fs::write(&temp, &bytes).is_err() {
                                continue;
                            }
                            if let Some(cloud_url) =
                                upload_tool_output_to_cloud(&temp_str, ctx).await
                            {
                                out.push_str(&format!("- {name}: {cloud_url}\n"));
                                cloud_urls.push(cloud_url);
                                uploaded += 1;
                            }
                            let _ = std::fs::remove_file(&temp);
                        }
                    }
                    if uploaded == 0 {
                        out.push_str("- (no assets uploaded — use Pexels media tools and the site's palette instead)\n");
                    }
                    if let Some(wid) = ctx.workflow_id {
                        if !cloud_urls.is_empty() {
                            let payload = serde_json::json!({
                                "urls": cloud_urls,
                                "source_url": url,
                            });
                            let _ = crate::services::workflow_artifact::WorkflowArtifact::save(
                                &ctx.app_state.db_pool,
                                wid,
                                "capture",
                                "capture_manifest",
                                Some(&payload.to_string()),
                                None,
                                None,
                                &serde_json::json!({}),
                            )
                            .await;
                        }
                    }
                    Some(out)
                }
                Err(error) => Some(format!("❌ {error}")),
            }
        }
        "list_skills" => {
            let mut out = String::from("Available skills (call load_skill with the exact id):\n");
            for skill in crate::services::skill_registry::discover_file_skills() {
                out.push_str(&format!("- {}: {}\n", skill.id, skill.description));
            }
            if let Ok(learned) = crate::services::skills::get_relevant_skills(
                &ctx.app_state.db_pool,
                None,
                None,
                ctx.user_id,
                20,
            )
            .await
            {
                for skill in learned {
                    out.push_str(&format!(
                        "- learned:{}: {}\n",
                        skill.id,
                        skill.description.unwrap_or_default()
                    ));
                }
            }
            Some(out)
        }
        "load_skill" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
            Some(
                match crate::services::skill_registry::load_skill(id, &ctx.app_state.db_pool).await
                {
                    Ok(body) => {
                        mark_skill_loaded(ctx.workflow_id, id);
                        format!("## Skill {id}\n\n{body}")
                    }
                    Err(error) => format!("❌ {error}"),
                },
            )
        }
        "load_skill_file" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            Some(
                match crate::services::skill_registry::load_skill_file(id, path) {
                    Ok(body) => format!("## Skill file {id}/{path}\n\n{body}"),
                    Err(error) => format!("❌ {error}"),
                },
            )
        }
        "search_skills" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let service_type = args.get("service_type").and_then(|v| v.as_str());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(5)
                .min(20) as usize;
            Some(
                match crate::services::skill_registry::search_learned_skills(
                    &ctx.app_state.db_pool,
                    ctx.app_state.qdrant_client.as_ref(),
                    service_type,
                    ctx.user_id,
                    query,
                    limit,
                )
                .await
                {
                    Ok(list) => {
                        let mut out = String::from("## Matching learned skills\n");
                        for skill in list {
                            out.push_str(&format!(
                                "- **{}** (id {}): {}\n",
                                skill.name,
                                skill.id,
                                skill.description.unwrap_or_default()
                            ));
                        }
                        out
                    }
                    Err(error) => format!("❌ Skill search failed: {error}"),
                },
            )
        }
        _ => None,
    }
}

pub async fn execute_tool_claude_with_context(
    name: &str,
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    if let Some(blocked) = orchestrator_gate(name, ctx).await {
        return blocked;
    }
    let node_start = start_tool_execution_node(name, args.clone(), ctx).await;
    if let Some(cached_result) = node_start
        .as_ref()
        .and_then(|node_start| node_start.cached_result.clone())
    {
        return cached_result;
    }
    let result = execute_tool_claude_with_context_inner(name, args, ctx).await;
    orchestrator_record(name, &result, ctx).await;
    finish_tool_execution_node(
        node_start
            .as_ref()
            .map(|node_start| node_start.node_key.as_str()),
        name,
        &result,
        ctx,
    )
    .await;
    result
}

async fn execute_tool_claude_with_context_inner(
    name: &str,
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    // Hard deny-list (Blender policy + clipping generative tools) — misrouted
    // calls die here in milliseconds instead of hanging to the workflow cap.
    if let Some(denied) = service_tool_deny(name, ctx).await {
        return denied;
    }
    if let Some(result) = execute_skill_tool(name, args, ctx).await {
        return result;
    }
    // Handle special tools that need AppState access
    if name == "view_video" {
        return execute_view_video_with_state_claude(args, ctx).await;
    }
    if name == "review_video" {
        return execute_review_video_with_state_claude(args, ctx).await;
    }
    if name == "view_image" {
        return execute_view_image_with_state_claude(args, ctx).await;
    }
    if name == "generate_text_to_speech" {
        let result = execute_generate_text_to_speech_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }
    if name == "generate_narration" {
        let result = execute_generate_narration_with_state(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }
    if name == "generate_sound_effect" {
        let result = execute_generate_sound_effect_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }
    if name == "generate_music" {
        let result = execute_generate_music_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }
    if name == "add_voiceover_to_video" {
        let result = execute_add_voiceover_to_video_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }
    if name == "transcribe_audio_url" {
        return execute_transcribe_audio_url_with_state_claude(args, ctx).await;
    }
    if name == "set_chat_title" {
        return execute_set_chat_title_with_state_claude(args, ctx).await;
    }
    if name == "vectorize_crawled_content" {
        return execute_vectorize_crawled_content_with_state_claude(args, ctx).await;
    }
    if name == "search_crawled_content" {
        return execute_search_crawled_content_with_state_claude(args, ctx).await;
    }

    // ── Query Tools (read-only DB lookups for re-editing) ────────────
    if name == "get_output_videos" {
        return execute_get_output_videos(args, ctx).await;
    }
    if name == "get_generated_artifacts" {
        return execute_get_generated_artifacts(args, ctx).await;
    }
    if name == "get_extracted_clips" {
        return execute_get_extracted_clips(args, ctx).await;
    }

    if name == "generate_long_form_video" {
        let result = execute_generate_long_form_video_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    if name == "generate_clip_compilation" {
        let result = execute_clip_compilation_value(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    // YouTube integration tools (READ-ONLY research tools)
    if name == "optimize_youtube_metadata" {
        return execute_optimize_youtube_metadata_with_state_claude(args, ctx).await;
    }
    if name == "analyze_youtube_performance" {
        return execute_analyze_youtube_performance_with_state_claude(args, ctx).await;
    }
    if name == "suggest_content_ideas" {
        return execute_suggest_content_ideas_with_state_claude(args, ctx).await;
    }
    if name == "search_youtube_trends" {
        return execute_search_youtube_trends_with_state_claude(args, ctx).await;
    }
    if name == "search_youtube_channels" {
        return execute_search_youtube_channels_with_state_claude(args, ctx).await;
    }

    // generate_image needs ctx to upload directly to cloud storage
    if name == "generate_image" || name == "text_to_image" {
        let mut args = args.clone();
        if name == "text_to_image" {
            if let Some(text) = args.get("text").and_then(|v| v.as_str()) {
                args["prompt"] = serde_json::json!(text);
            }
            if let Some(img_count) = args.get("number_of_images").and_then(|v| v.as_i64()) {
                if img_count > 1 {
                    let current = args
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("image");
                    args["prompt"] = serde_json::json!(format!("{} x{}", current, img_count));
                }
            }
            if args.get("output_file").and_then(|v| v.as_str()).is_none() {
                args["output_file"] = serde_json::json!("outputs/text_to_image.png");
            }
            if let Some(obj) = args.as_object_mut() {
                obj.remove("text");
                obj.remove("number_of_images");
            }
        }
        let result = execute_generate_image_with_state_claude(&args, ctx).await;
        return finalize_special_tool_result_value("generate_image", &args, result, ctx).await;
    }

    // submit_final_answer needs ctx to return cloud URLs instead of local hash URLs
    if name == "submit_final_answer" {
        let result = execute_submit_final_answer_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    // auto_generate_video needs ctx for BlenderMCPClient (video_source param)
    if name == "auto_generate_video" {
        let result = execute_auto_generate_video_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    // BlenderMCPServer tools (all need AppState for the client)
    if name == "blender_generate_scene_type" {
        return "blender_generate_scene_type is PERMANENTLY DISABLED on this deployment (no GPU). Do NOT retry. Use hyperframes_render with CSS perspective/parallax for 3D-looking depth.".to_string();
    }
    if name == "manim_execute_script" {
        return "manim_execute_script is PERMANENTLY DISABLED on this deployment (no BlenderMCP backend). Do NOT retry. Convert your scene to an HTML/CSS composition and call hyperframes_render directly.".to_string();
    }
    // add_audio must recover the deterministic render artifacts when the model
    // passes a guessed local filename instead of the cloud URL we returned.
    if name == "add_audio" {
        let result = execute_add_audio_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    // HyperFrames CPU rendering (needs ctx for AppState client + R2 upload)
    if name == "hyperframes_render" {
        let result = execute_hyperframes_render_with_state_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    if name == "run_director" {
        let result = execute_run_director_claude(args, ctx).await;
        return finalize_special_tool_result_value(name, args, result, ctx).await;
    }

    // pexels_download_video and pexels_download_photo with cloud upload (Claude)
    if name == "pexels_download_video" {
        let result = execute_pexels_download_video_claude(args).await;
        if !result.starts_with("❌") && !result.starts_with("Error") {
            if let Some(output_path) = extract_output_path_from_args(args) {
                upload_pexels_download_to_cloud(&output_path, ctx).await;
                persist_tool_output(
                    name,
                    &output_path,
                    serde_json::to_string(args).ok(),
                    &result,
                    ctx,
                )
                .await;
            }
        }
        return result;
    }
    if name == "pexels_download_photo" {
        let result = execute_pexels_download_photo_claude(args).await;
        if !result.starts_with("❌") && !result.starts_with("Error") {
            if let Some(output_path) = extract_output_path_from_args(args) {
                upload_pexels_download_to_cloud(&output_path, ctx).await;
                persist_tool_output(
                    name,
                    &output_path,
                    serde_json::to_string(args).ok(),
                    &result,
                    ctx,
                )
                .await;
            }
        }
        return result;
    }

    // Execute the tool first
    let result = execute_tool_claude(name, args).await;

    // If tool succeeded and created an output file, save it to DB and upload to R2
    if !result.starts_with("❌") && !result.starts_with("Error") {
        if let Some(output_path) = extract_output_path_from_args(args) {
            persist_tool_output(
                name,
                &output_path,
                serde_json::to_string(args).ok(),
                &result,
                ctx,
            )
            .await;

            // Upload to R2 immediately and return cloud URL so the agent can use it
            if let Some(cloud_url) = upload_tool_output_to_cloud(&output_path, ctx).await {
                // Update DB record with cloud URL (in case persist didn't find a marker file)
                let _ = sqlx::query("UPDATE output_videos SET r2_url = $1 WHERE file_path = $2")
                    .bind(&cloud_url)
                    .bind(&output_path)
                    .execute(&ctx.app_state.db_pool)
                    .await;
                return format!("{}\n📤 Cloud URL: {}", result.trim(), cloud_url);
            }
        }
    }

    result
}

/// Execute a tool with full context for Gemini
pub async fn execute_tool_gemini_with_context(
    name: &str,
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    // Safety net for the search_tools meta-tool on paths that don't do dynamic
    // toolset expansion (Gemini-native fallback, other agents): still return the
    // catalog matches so the model gets a useful result. The OpenAI-format loops
    // intercept search_tools earlier via execute_tool_call_in_loop (with expansion).
    if name == "search_tools" {
        return crate::ai_tool_selector::execute_search_tools(args).0;
    }
    if let Some(blocked) = orchestrator_gate(name, ctx).await {
        return blocked;
    }
    let node_start = start_tool_execution_node(name, serde_json::json!(args), ctx).await;
    if let Some(cached_result) = node_start
        .as_ref()
        .and_then(|node_start| node_start.cached_result.clone())
    {
        return cached_result;
    }
    let result = execute_tool_gemini_with_context_inner(name, args, ctx).await;
    orchestrator_record(name, &result, ctx).await;
    finish_tool_execution_node(
        node_start
            .as_ref()
            .map(|node_start| node_start.node_key.as_str()),
        name,
        &result,
        ctx,
    )
    .await;
    result
}

/// Try Gemini vision analysis, fall back to NIM vision on 503/5xx errors.
async fn analyze_image_gemini_nim_fallback(
    image_bytes: &[u8],
    prompt: &str,
    nim_vision: Option<&crate::nvidia_nim_client::NvidiaNimClient>,
) -> String {
    // NVIDIA NIM vision is the default (owner directive Oct 20 2026): the free
    // NIM endpoints work, while Gemini is capped at 5 requests/minute and 429s
    // under any real agent load.
    if let Some(nim) = nim_vision {
        match nim.analyze_image_bytes(image_bytes, prompt).await {
            Ok(text) => return text,
            Err(e) => tracing::warn!("NIM vision failed, trying Gemini: {}", e),
        }
    } else if let Ok(nim_key) = std::env::var("NVIDIA_API_KEY") {
        if !nim_key.trim().is_empty() {
            let nim = crate::nvidia_nim_client::NvidiaNimClient::new_vision(nim_key);
            match nim.analyze_image_bytes(image_bytes, prompt).await {
                Ok(text) => return text,
                Err(e) => tracing::warn!("NIM vision failed, trying Gemini: {}", e),
            }
        }
    }

    // Fallback: Gemini vision (quota-walled, last resort)
    if let Ok(api_key) = std::env::var("GEMINI_API_KEY") {
        if !api_key.is_empty() {
            let client = crate::gemini_client::GeminiClient::new(api_key);
            return match client.analyze_image_bytes(image_bytes, prompt).await {
                Ok(text) => text,
                Err(e) => format!("❌ NIM + Gemini vision both failed: {}", e),
            };
        }
    }

    "❌ No vision provider available (NIM and Gemini unavailable)".to_string()
}

async fn execute_tool_gemini_with_context_inner(
    name: &str,
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    // Hard deny-list (same guard as the Claude arm).
    if let Some(denied) = service_tool_deny(name, ctx).await {
        return denied;
    }
    if let Some(result) =
        execute_skill_tool(name, &serde_json::to_value(args).unwrap_or_default(), ctx).await
    {
        return result;
    }
    // Handle special tools that need AppState access
    if name == "view_video" {
        return execute_view_video_with_state_gemini(args, ctx).await;
    }
    if name == "review_video" {
        return execute_review_video_with_state_gemini(args, ctx).await;
    }
    if name == "view_image" {
        return execute_view_image_with_state_gemini(args, ctx).await;
    }
    if name == "generate_text_to_speech" {
        let result = execute_generate_text_to_speech_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    if name == "generate_narration" {
        let value = serde_json::to_value(args).unwrap_or_default();
        let result = execute_generate_narration_with_state(&value, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    if name == "generate_sound_effect" {
        let result = execute_generate_sound_effect_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    if name == "generate_music" {
        let result = execute_generate_music_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    if name == "add_voiceover_to_video" {
        let result = execute_add_voiceover_to_video_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    if name == "transcribe_audio_url" {
        return execute_transcribe_audio_url_with_state_gemini(args, ctx).await;
    }
    if name == "set_chat_title" {
        return execute_set_chat_title_with_state_gemini(args, ctx).await;
    }
    if name == "vectorize_crawled_content" {
        return execute_vectorize_crawled_content_with_state_gemini(args, ctx).await;
    }
    if name == "search_crawled_content" {
        return execute_search_crawled_content_with_state_gemini(args, ctx).await;
    }

    // ── Query Tools (read-only DB lookups for re-editing) ────────────
    if name == "get_output_videos" {
        return execute_get_output_videos(&serde_json::to_value(args).unwrap_or_default(), ctx)
            .await;
    }
    if name == "get_generated_artifacts" {
        return execute_get_generated_artifacts(
            &serde_json::to_value(args).unwrap_or_default(),
            ctx,
        )
        .await;
    }
    if name == "get_extracted_clips" {
        return execute_get_extracted_clips(&serde_json::to_value(args).unwrap_or_default(), ctx)
            .await;
    }

    if name == "generate_long_form_video" {
        let result = execute_generate_long_form_video_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }

    if name == "generate_clip_compilation" {
        let result = execute_clip_compilation_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }

    // Blender MCP tools — 3D rendering, Manim, thumbnails, data viz
    if name == "blender_generate_scene_type" {
        return "blender_generate_scene_type is PERMANENTLY DISABLED (no GPU). Do NOT retry. Use hyperframes_render instead.".to_string();
    }
    if name == "manim_execute_script" {
        return "manim_execute_script is PERMANENTLY DISABLED. Do NOT retry. Use hyperframes_render with an HTML/CSS composition instead.".to_string();
    }
    // add_audio must recover the deterministic render artifacts when the model
    // passes a guessed local filename instead of the cloud URL we returned.
    if name == "add_audio" {
        let result = execute_add_audio_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }

    // HyperFrames CPU rendering (needs ctx for AppState client + R2 upload)
    if name == "hyperframes_render" {
        let result = execute_hyperframes_render_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    if name == "run_director" {
        let result = execute_run_director_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }
    // Old individual blender_generate_* tools are removed — use blender_generate_scene_type instead

    // generate_image needs ctx to upload directly to cloud storage
    if name == "generate_image" || name == "text_to_image" {
        let mut args = args.clone();
        // text_to_image may use different parameter names; normalize them
        if name == "text_to_image" {
            if let Some(text) = args.get("text").and_then(|v| v.as_str()) {
                args.insert("prompt".to_string(), serde_json::json!(text));
            }
            if let Some(img_count) = args.get("number_of_images").and_then(|v| v.as_i64()) {
                if img_count > 1 {
                    args.insert(
                        "prompt".to_string(),
                        serde_json::json!(format!(
                            "{} x{}",
                            args.get("prompt")
                                .and_then(|v| v.as_str())
                                .unwrap_or("image"),
                            img_count
                        )),
                    );
                }
            }
            args.entry("output_file".to_string())
                .or_insert_with(|| serde_json::json!("outputs/text_to_image.png"));
            args.remove("text");
            args.remove("number_of_images");
        }
        let result = execute_generate_image_with_state_gemini(&args, ctx).await;
        return finalize_special_tool_result_gemini("generate_image", &args, result, ctx).await;
    }

    // submit_final_answer needs ctx to return cloud URLs instead of local hash URLs
    if name == "submit_final_answer" {
        let result = execute_submit_final_answer_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }

    // auto_generate_video needs ctx for BlenderMCPClient (video_source param)
    if name == "auto_generate_video" {
        let result = execute_auto_generate_video_with_state_gemini(args, ctx).await;
        return finalize_special_tool_result_gemini(name, args, result, ctx).await;
    }

    // YouTube integration tools (READ-ONLY research tools)
    if name == "optimize_youtube_metadata" {
        return execute_optimize_youtube_metadata_with_state_gemini(args, ctx).await;
    }
    if name == "analyze_youtube_performance" {
        return execute_analyze_youtube_performance_with_state_gemini(args, ctx).await;
    }
    if name == "suggest_content_ideas" {
        return execute_suggest_content_ideas_with_state_gemini(args, ctx).await;
    }
    if name == "search_youtube_trends" {
        return execute_search_youtube_trends_with_state_gemini(args, ctx).await;
    }
    if name == "search_youtube_channels" {
        return execute_search_youtube_channels_with_state_gemini(args, ctx).await;
    }

    // pexels_download_video and pexels_download_photo with cloud upload
    if name == "pexels_download_video" {
        let result = execute_pexels_download_video_gemini(args).await;
        if !result.starts_with("❌") && !result.starts_with("Error") {
            if let Some(output_path) = extract_output_path_from_gemini_args(args) {
                upload_pexels_download_to_cloud(&output_path, ctx).await;
                persist_tool_output(
                    name,
                    &output_path,
                    serde_json::to_string(args).ok(),
                    &result,
                    ctx,
                )
                .await;
            }
        }
        return result;
    }
    if name == "pexels_download_photo" {
        let result = execute_pexels_download_photo_gemini(args).await;
        if !result.starts_with("❌") && !result.starts_with("Error") {
            if let Some(output_path) = extract_output_path_from_gemini_args(args) {
                upload_pexels_download_to_cloud(&output_path, ctx).await;
                persist_tool_output(
                    name,
                    &output_path,
                    serde_json::to_string(args).ok(),
                    &result,
                    ctx,
                )
                .await;
            }
        }
        return result;
    }

    // Execute the tool first
    let result = execute_tool_gemini(name, args).await;

    // If tool succeeded and created an output file, save it to DB and upload to R2
    if !result.starts_with("❌") && !result.starts_with("Error") {
        if let Some(output_path) = extract_output_path_from_gemini_args(args) {
            persist_tool_output(
                name,
                &output_path,
                serde_json::to_string(args).ok(),
                &result,
                ctx,
            )
            .await;

            // Upload to R2 immediately and return cloud URL so the agent can use it
            if let Some(cloud_url) = upload_tool_output_to_cloud(&output_path, ctx).await {
                // Update DB record with cloud URL (in case persist didn't find a marker file)
                let _ = sqlx::query("UPDATE output_videos SET r2_url = $1 WHERE file_path = $2")
                    .bind(&cloud_url)
                    .bind(&output_path)
                    .execute(&ctx.app_state.db_pool)
                    .await;
                return format!("{}\n📤 Cloud URL: {}", result.trim(), cloud_url);
            }
        }
    }

    result
}

/// Extract output file path from tool arguments
fn extract_output_path_from_args(args: &Value) -> Option<String> {
    args.get("output_file")
        .or_else(|| args.get("output_path"))
        .or_else(|| args.get("output"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Extract output file path from Gemini-style arguments
fn extract_output_path_from_gemini_args(args: &HashMap<String, Value>) -> Option<String> {
    args.get("output_file")
        .or_else(|| args.get("output_path"))
        .or_else(|| args.get("output"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Get database session ID from UUID session string
async fn get_session_db_id(session_uuid: &str, app_state: &Arc<AppState>) -> Result<i32, String> {
    sqlx::query_scalar::<_, i32>("SELECT id FROM chat_sessions WHERE session_uuid = $1")
        .bind(session_uuid)
        .fetch_one(&app_state.db_pool)
        .await
        .map_err(|e| format!("Failed to get session DB ID: {}", e))
}

/// Execute a tool by name with the provided arguments (for Claude - uses Value)
pub async fn execute_tool_claude(name: &str, args: &Value) -> String {
    match name {
        // Core operations
        "trim_video" => execute_trim_video_claude(args),
        "merge_videos" => execute_merge_videos_claude(args),
        "analyze_video" => execute_analyze_video_claude(args),
        "split_video" => execute_split_video_claude(args),

        // Visual effects
        "add_text_overlay" => execute_add_text_overlay_claude(args),
        "apply_filter" => execute_apply_filter_claude(args),
        "add_overlay" => execute_add_overlay_claude(args),
        "adjust_color" => execute_adjust_color_claude(args),
        "add_subtitles" => execute_add_subtitles_claude(args),
        "add_transition" => execute_add_transition_claude(args),
        "add_animated_text" => execute_add_animated_text_claude(args),
        "apply_filter_chain" => execute_apply_filter_chain_claude(args),
        "apply_audio_effect" => execute_apply_audio_effect_claude(args),
        "deinterlace_video" => execute_deinterlace_video_claude(args),
        "export_custom_quality" => execute_export_custom_quality_claude(args),

        // Transform operations
        "resize_video" => execute_resize_video_claude(args),
        "crop_video" => execute_crop_video_claude(args),
        "rotate_video" => execute_rotate_video_claude(args),
        "adjust_speed" => execute_adjust_speed_claude(args),
        "flip_video" => execute_flip_video_claude(args),
        "scale_video" => execute_scale_video_claude(args),

        // Audio operations
        "extract_audio" => execute_extract_audio_claude(args),
        "add_background_music" => {
            let input = args["input_file"].as_str().unwrap_or("");
            let output_raw = args["output_file"].as_str().unwrap_or("");
            let output = ensure_outputs_directory(output_raw);
            let mood = args["mood"].as_str().unwrap_or("");
            let volume = args["music_volume"].as_f64().unwrap_or(0.25) as f32;
            let offset = args["offset_seconds"].as_f64().unwrap_or(0.0);
            let fade = args["fade_seconds"].as_f64().unwrap_or(1.5) as f32;
            let explicit = args["music_file"].as_str().unwrap_or("");

            if input.is_empty() || output_raw.is_empty() {
                return "❌ add_background_music: input_file and output_file are required"
                    .to_string();
            }

            // Explicit music file wins; otherwise pick a bundled bed by mood
            let music_file = if !explicit.is_empty() {
                explicit.to_string()
            } else {
                match crate::services::music_bed::pick_music_bed(mood) {
                    Some(bed) => {
                        format!("{}/{}", crate::services::music_bed::MUSIC_LIBRARY_DIR, bed)
                    }
                    None => {
                        let beds = crate::services::music_bed::list_music_beds();
                        if beds.is_empty() {
                            return "❌ add_background_music: no music beds found in music_library/".to_string();
                        }
                        format!(
                            "{}/{}",
                            crate::services::music_bed::MUSIC_LIBRARY_DIR,
                            beds[0]
                        )
                    }
                }
            };
            let music_file = music_file.replace(
                "MUSIC_LIBRARY_DIR_PLACEHOLDER",
                crate::services::music_bed::MUSIC_LIBRARY_DIR,
            );

            crate::services::music_bed::add_background_music_impl(
                input,
                &music_file,
                &output,
                volume,
                offset,
                fade,
                fade,
            )
            .map(|out| format!("✅ Background music added ({}): {}", music_file, out))
            .unwrap_or_else(|e| format!("❌ add_background_music failed: {e}"))
        }
        "add_audio" => execute_add_audio_claude(args),
        "adjust_volume" => execute_adjust_volume_claude(args),
        "fade_audio" => execute_fade_audio_claude(args),

        // Export operations
        "convert_format" => execute_convert_format_claude(args),
        "compress_video" => execute_compress_video_claude(args),
        "export_for_platform" => execute_export_for_platform_claude(args),
        "create_thumbnail" => execute_create_thumbnail_claude(args),
        "extract_frames" => execute_extract_frames_claude(args),

        // Advanced operations
        "picture_in_picture" => execute_picture_in_picture_claude(args),
        "chroma_key" => execute_chroma_key_claude(args),
        "split_screen" => execute_split_screen_claude(args),
        "stabilize_video" => execute_stabilize_video_claude(args),

        // AI/Generation tools
        "pexels_search" => execute_pexels_search_claude(args).await,
        "polyfork_search_assets" => execute_polyfork_search(args).await,
        "pexels_download_video" => execute_pexels_download_video_claude(args).await,
        "pexels_download_photo" => execute_pexels_download_photo_claude(args).await,
        "pexels_get_trending" => execute_pexels_get_trending_claude(args).await,
        "pexels_get_curated" => execute_pexels_get_curated_claude(args).await,
        "analyze_image" => execute_analyze_image_claude(args).await,
        "generate_text_to_speech" => execute_generate_text_to_speech_placeholder_claude(args).await,
        "generate_sound_effect" => execute_generate_sound_effect_placeholder_claude(args).await,
        "generate_music" => execute_generate_music_placeholder_claude(args).await,
        "add_voiceover_to_video" => execute_add_voiceover_placeholder_claude(args).await,
        "transcribe_audio_url" => execute_transcribe_audio_url_placeholder_claude(args).await,
        "generate_video_script" => execute_generate_video_script_claude(args).await,
        "create_blank_video" => execute_create_blank_video_claude(args),
        "generate_image" => execute_generate_image_claude(args).await,
        "edit_image" => execute_edit_image_claude(args).await,
        "browserbase_crawl_website" => execute_browserbase_crawl_website_claude(args).await,
        "auto_generate_video" => execute_auto_generate_video_claude(args).await,
        "generate_video_queries" => execute_generate_video_queries_claude(args),
        "sketchfab_search" => execute_sketchfab_search_claude(args).await,
        "sketchfab_get_model" => execute_sketchfab_get_model_claude(args).await,
        "sketchfab_download" => execute_sketchfab_download_claude(args).await,
        "analyze_pexels_thumbnail" => execute_analyze_pexels_thumbnail_claude(args).await,
        "verify_clip_quality_tool" => execute_verify_clip_quality_tool_claude(args),
        "run_video_qa" => execute_run_video_qa_claude(args),
        "view_video" => execute_view_video_claude(args).await,
        "review_video" => execute_review_video_claude(args).await,
        "view_image" => execute_view_image_claude(args).await,

        // Control tools
        "submit_final_answer" => execute_submit_final_answer_claude(args),

        // New tools — Batch 1
        "create_thumbnail_hd" => execute_create_thumbnail_hd_claude(args),
        "get_video_duration" => execute_get_video_duration_claude(args),

        // New tools — Batch 2 Color Grading
        "adjust_hue" => execute_adjust_hue_claude(args),
        "color_balance" => execute_color_balance_claude(args),
        "normalize_video" => execute_normalize_video_claude(args),
        "apply_lut" => execute_apply_lut_claude(args),

        // New tools — Batch 3 Denoising & Sharpening
        "denoise_video" => execute_denoise_video_claude(args),
        "unsharp_mask" => execute_unsharp_mask_claude(args),
        "reduce_noise" => execute_reduce_noise_claude(args),

        // New tools — Batch 4 Audio Processing
        "compress_audio" => execute_compress_audio_claude(args),
        "normalize_audio" => execute_normalize_audio_claude(args),
        "equalize_audio" => execute_equalize_audio_claude(args),
        "gate_audio" => execute_gate_audio_claude(args),
        "denoise_audio" => execute_denoise_audio_claude(args),

        // New tools — Batch 5 Composition & Layout
        "pad_video" => execute_pad_video_claude(args),
        "blend_videos" => execute_blend_videos_claude(args),
        "stack_videos" => execute_stack_videos_claude(args),
        "add_vignette" => execute_add_vignette_claude(args),
        "draw_box" => execute_draw_box_claude(args),

        // New tools — Batch 6 Motion, Time & Frame
        "reverse_video" => execute_reverse_video_claude(args),
        "loop_video" => execute_loop_video_claude(args),
        "zoompan" => execute_zoompan_claude(args),
        "minterpolate" => execute_minterpolate_claude(args),

        // New tools — Batch 7 Media Analysis
        "detect_scene_changes" => execute_detect_scene_changes_claude(args),
        "measure_loudness" => execute_measure_loudness_claude(args),
        "detect_silence" => execute_detect_silence_claude(args),

        // New tools — Batch 8 Advanced Color Grading
        "adjust_curves" => execute_adjust_curves_claude(args),
        "adjust_levels" => execute_adjust_levels_claude(args),
        "split_tone" => execute_split_tone_claude(args),
        "convert_colorspace" => execute_convert_colorspace_claude(args),
        "apply_tonemap" => execute_apply_tonemap_claude(args),

        // New tools — Batch 9 Audio Tone Shaping
        "filter_highpass" => execute_filter_highpass_claude(args),
        "filter_lowpass" => execute_filter_lowpass_claude(args),
        "adjust_bass" => execute_adjust_bass_claude(args),
        "adjust_treble" => execute_adjust_treble_claude(args),
        "audio_compand" => execute_audio_compand_claude(args),
        "add_audio_delay" => execute_add_audio_delay_claude(args),
        "add_phaser" => execute_add_phaser_claude(args),

        // New tools — Batch 10 Audio Restoration
        "remove_clicks" => execute_remove_clicks_claude(args),
        "restore_clipping" => execute_restore_clipping_claude(args),
        "remove_silence" => execute_remove_silence_claude(args),

        // New tools — Batch 11 Quality Metrics
        "compare_ssim" => execute_compare_ssim_claude(args),
        "compare_psnr" => execute_compare_psnr_claude(args),
        "analyze_audio_stats" => execute_analyze_audio_stats_claude(args),
        "analyze_video_signal" => execute_analyze_video_signal_claude(args),

        // New tools — Batch 12 Geometric Transforms
        "correct_perspective" => execute_correct_perspective_claude(args),
        "correct_lens" => execute_correct_lens_claude(args),
        "apply_shear" => execute_apply_shear_claude(args),

        // New tools — Batch 13 Temporal Frame Effects
        "blend_frames" => execute_blend_frames_claude(args),
        "temporal_median" => execute_temporal_median_claude(args),
        "convert_framerate" => execute_convert_framerate_claude(args),
        "tile_frames" => execute_tile_frames_claude(args),

        // New tools — Batch 14 Spatial Audio
        "adjust_stereo_width" => execute_adjust_stereo_width_claude(args),
        "apply_stereo_widen" => execute_apply_stereo_widen_claude(args),
        "mix_audio_channels" => execute_mix_audio_channels_claude(args),

        // Phase D — Professional Finishing
        "adjust_color_temperature" => execute_adjust_color_temperature_claude(args),
        "adjust_vibrance" => execute_adjust_vibrance_claude(args),
        "remove_flicker" => execute_remove_flicker_claude(args),
        "denoise_video_bm3d" => execute_denoise_video_bm3d_claude(args),
        "deshake_video" => execute_deshake_video_claude(args),
        "measure_lufs" => execute_measure_lufs_claude(args),
        "parametric_eq" => execute_parametric_eq_claude(args),
        "audio_limiter" => execute_audio_limiter_claude(args),
        "reduce_sibilance" => execute_reduce_sibilance_claude(args),
        "denoise_speech_rnn" => execute_denoise_speech_rnn_claude(args),

        // Phase E — Vectorscope, Waveform, Grid, LumaKey, Binaural, Modulation
        "analyze_vectorscope" => execute_analyze_vectorscope_claude(args),
        "analyze_waveform" => execute_analyze_waveform_claude(args),
        "draw_grid" => execute_draw_grid_claude(args),
        "grid_stack_videos" => execute_grid_stack_videos_claude(args),
        "luma_key" => execute_luma_key_claude(args),
        "render_binaural" => execute_render_binaural_claude(args),
        "add_vibrato" => execute_add_vibrato_claude(args),
        "add_tremolo" => execute_add_tremolo_claude(args),
        "add_flanger" => execute_add_flanger_claude(args),
        "denoise_audio_nlm" => execute_denoise_audio_nlm_claude(args),

        // Phase F — Niche/Specialised
        "displace_video" => execute_displace_video_claude(args),
        "decimate_frames" => execute_decimate_frames_claude(args),
        "denoise_video_owden" => execute_denoise_video_owden_claude(args),
        "despill_video" => execute_despill_video_claude(args),
        "remap_pixels" => execute_remap_pixels_claude(args),
        "adjust_exposure" => execute_adjust_exposure_claude(args),
        "measure_vmaf" => execute_measure_vmaf_claude(args),
        "shift_audio_frequency" => execute_shift_audio_frequency_claude(args),
        "apply_audio_pulsator" => execute_apply_audio_pulsator_claude(args),
        "enhance_dialogue" => execute_enhance_dialogue_claude(args),
        "split_audio_channels" => execute_split_audio_channels_claude(args),
        "map_audio_channels" => execute_map_audio_channels_claude(args),
        "merge_audio_inputs" => execute_merge_audio_inputs_claude(args),
        "apply_crossfeed" => execute_apply_crossfeed_claude(args),
        "apply_extrastereo" => execute_apply_extrastereo_claude(args),
        "apply_firequalizer" => execute_apply_firequalizer_claude(args),
        "apply_biquad" => execute_apply_biquad_claude(args),
        "filter_bandpass" => execute_filter_bandpass_claude(args),
        "filter_bandreject" => execute_filter_bandreject_claude(args),
        "boost_sub_bass" => execute_boost_sub_bass_claude(args),
        "detect_objects_dnn" => execute_detect_objects_dnn_claude(args),
        "classify_frames_dnn" => execute_classify_frames_dnn_claude(args),
        "upscale_super_resolution" => execute_upscale_super_resolution_claude(args),
        "remove_rain_ai" => execute_remove_rain_ai_claude(args),
        "detect_frozen_frames" => execute_detect_frozen_frames_claude(args),
        "apply_edgedetect" => execute_apply_edgedetect_claude(args),
        "zoom_pan" => execute_zoom_pan_claude(args),
        "chromatic_aberration" => execute_chromatic_aberration_claude(args),
        "temporal_blend" => execute_temporal_blend_claude(args),
        "motion_interpolate" => execute_motion_interpolate_claude(args),
        "correct_lens_simple" => execute_correct_lens_simple_claude(args),
        "deinterlace_yadif" => execute_deinterlace_yadif_claude(args),
        "correct_perspective_linear" => execute_correct_perspective_linear_claude(args),
        "colorize_video" => execute_colorize_video_claude(args),
        "denoise_hqdn3d" => execute_denoise_hqdn3d_claude(args),
        "add_echo" => execute_add_echo_claude(args),
        "noise_gate" => execute_noise_gate_claude(args),
        "compress_dynamics" => execute_compress_dynamics_claude(args),
        "add_chorus" => execute_add_chorus_claude(args),
        "widen_stereo" => execute_widen_stereo_claude(args),
        "normalize_speech" => execute_normalize_speech_claude(args),
        "remove_silence_simple" => execute_remove_silence_simple_claude(args),
        "soft_clip_audio" => execute_soft_clip_audio_claude(args),
        "segment_video" => execute_segment_video_claude(args),
        "pad_video_time" => execute_pad_video_time_claude(args),
        "encode_vp9" => execute_encode_vp9_claude(args),
        "encode_av1" => execute_encode_av1_claude(args),
        "encode_hevc" => execute_encode_hevc_claude(args),
        "encode_opus" => execute_encode_opus_claude(args),
        "encode_hdr10" => execute_encode_hdr10_claude(args),
        "encode_nvenc" => execute_encode_nvenc_claude(args),
        "encode_vaapi" => execute_encode_vaapi_claude(args),
        "encode_qsv" => execute_encode_qsv_claude(args),
        "encode_prores" => execute_encode_prores_claude(args),
        "encode_dnxhd" => execute_encode_dnxhd_claude(args),
        "encode_gif" => execute_encode_gif_claude(args),
        "encode_webm" => execute_encode_webm_claude(args),
        "stabilize_video_2pass" => execute_stabilize_video_2pass_claude(args),
        "apply_lut_rgb" => execute_apply_lut_rgb_claude(args),
        "apply_hsvhold" => execute_apply_hsvhold_claude(args),
        "convert_pixel_format" => execute_convert_pixel_format_claude(args),
        "apply_setsar" => execute_apply_setsar_claude(args),
        "apply_random_frames" => execute_apply_random_frames_claude(args),
        "visualize_cqt" => execute_visualize_cqt_claude(args),
        "visualize_frequencies" => execute_visualize_frequencies_claude(args),
        "apply_audio_iir" => execute_apply_audio_iir_claude(args),
        "apply_audio_expression" => execute_apply_audio_expression_claude(args),
        "convert_audio_format" => execute_convert_audio_format_claude(args),
        "apply_cross_correlate" => execute_apply_cross_correlate_claude(args),
        "apply_audio_multiply" => execute_apply_audio_multiply_claude(args),
        "apply_audio_contrast" => execute_apply_audio_contrast_claude(args),
        "decode_hdcd" => execute_decode_hdcd_claude(args),
        "scale_to_reference" => execute_scale_to_reference_claude(args),
        "apply_fieldorder" => execute_apply_fieldorder_claude(args),
        "optimize_gif_palette" => execute_optimize_gif_palette_claude(args),
        "apply_hsv_key" => execute_apply_hsv_key_claude(args),
        "apply_lut_yuv" => execute_apply_lut_yuv_claude(args),
        "apply_freezeframes" => execute_apply_freezeframes_claude(args),
        "draw_signal_graph" => execute_draw_signal_graph_claude(args),
        "measure_video_entropy" => execute_measure_video_entropy_claude(args),
        "apply_compensation_delay" => execute_apply_compensation_delay_claude(args),
        "apply_earwax" => execute_apply_earwax_claude(args),
        "apply_allpass_filter" => execute_apply_allpass_filter_claude(args),
        "apply_highshelf" => execute_apply_highshelf_claude(args),
        "apply_lowshelf" => execute_apply_lowshelf_claude(args),
        "apply_surround_upmix" => execute_apply_surround_upmix_claude(args),
        "detect_volume_levels" => execute_detect_volume_levels_claude(args),
        "extract_alpha_channel" => execute_extract_alpha_channel_claude(args),
        "merge_alpha_channel" => execute_merge_alpha_channel_claude(args),
        "apply_framestep" => execute_apply_framestep_claude(args),
        "apply_swaprect" => execute_apply_swaprect_claude(args),
        "apply_fillborders" => execute_apply_fillborders_claude(args),
        "apply_chromanr" => execute_apply_chromanr_claude(args),
        "apply_weave" => execute_apply_weave_claude(args),
        "apply_interlace" => execute_apply_interlace_claude(args),
        "denoise_audio_fft" => execute_denoise_audio_fft_claude(args),
        "loop_audio" => execute_loop_audio_claude(args),
        "apply_dc_shift" => execute_apply_dc_shift_claude(args),
        "measure_dynamic_range" => execute_measure_dynamic_range_claude(args),
        "apply_single_eq_band" => execute_apply_single_eq_band_claude(args),
        "apply_stereotools" => execute_apply_stereotools_claude(args),
        "apply_asetrate" => execute_apply_asetrate_claude(args),
        "apply_xfade_transition" => execute_apply_xfade_transition_claude(args),
        "apply_color_key" => execute_apply_color_key_claude(args),
        "apply_monochrome" => execute_apply_monochrome_claude(args),
        "apply_maskedmerge" => execute_apply_maskedmerge_claude(args),
        "convert_360_video" => execute_convert_360_video_claude(args),
        "fix_banding" => execute_fix_banding_claude(args),
        "apply_greyedge" => execute_apply_greyedge_claude(args),
        "apply_fade_video" => execute_apply_fade_video_claude(args),
        "normalize_loudness" => execute_normalize_loudness_claude(args),
        "dynamic_audio_normalize" => execute_dynamic_audio_normalize_claude(args),
        "resample_audio" => execute_resample_audio_claude(args),
        "trim_audio" => execute_trim_audio_claude(args),
        "apply_crystalizer" => execute_apply_crystalizer_claude(args),
        "multiband_compress" => execute_multiband_compress_claude(args),
        "apply_super_equalizer" => execute_apply_super_equalizer_claude(args),
        "apply_colormatrix" => execute_apply_colormatrix_claude(args),
        "apply_chromashift" => execute_apply_chromashift_claude(args),
        "apply_cas" => execute_apply_cas_claude(args),
        "apply_nlmeans_video" => execute_apply_nlmeans_video_claude(args),
        "apply_spp" => execute_apply_spp_claude(args),
        "apply_pp" => execute_apply_pp_claude(args),
        "apply_mestimate" => execute_apply_mestimate_claude(args),
        "apply_midequalizer" => execute_apply_midequalizer_claude(args),
        "apply_median_spatial" => execute_apply_median_spatial_claude(args),
        "apply_acrusher" => execute_apply_acrusher_claude(args),
        "apply_atempo" => execute_apply_atempo_claude(args),
        "apply_asetnsamples" => execute_apply_asetnsamples_claude(args),
        "apply_apad" => execute_apply_apad_claude(args),
        "apply_asubcut" => execute_apply_asubcut_claude(args),
        "apply_asupercut" => execute_apply_asupercut_claude(args),
        "apply_threshold" => execute_apply_threshold_claude(args),
        "apply_maskedclamp" => execute_apply_maskedclamp_claude(args),
        "apply_roberts" => execute_apply_roberts_claude(args),
        "apply_sobel" => execute_apply_sobel_claude(args),
        "apply_prewitt" => execute_apply_prewitt_claude(args),
        "apply_kirsch" => execute_apply_kirsch_claude(args),
        "apply_video_limiter" => execute_apply_video_limiter_claude(args),
        "apply_bilateral" => execute_apply_bilateral_claude(args),
        "apply_unsharp_mask" => execute_apply_unsharp_mask_claude(args),
        "apply_lagfun" => execute_apply_lagfun_claude(args),
        "apply_tinterlace" => execute_apply_tinterlace_claude(args),
        "apply_datascope" => execute_apply_datascope_claude(args),
        "apply_fspp" => execute_apply_fspp_claude(args),
        "apply_haas" => execute_apply_haas_claude(args),
        "apply_aemphasis" => execute_apply_aemphasis_claude(args),
        "apply_negate" => execute_apply_negate_claude(args),
        "apply_pixelize" => execute_apply_pixelize_claude(args),
        "apply_colorlevels" => execute_apply_colorlevels_claude(args),
        "apply_pseudocolor" => execute_apply_pseudocolor_claude(args),
        "apply_colorhold" => execute_apply_colorhold_claude(args),
        "apply_shuffleplanes" => execute_apply_shuffleplanes_claude(args),
        "detect_black_frames" => execute_detect_black_frames_claude(args),
        "detect_interlace_type" => execute_detect_interlace_type_claude(args),
        "apply_vstack" => execute_apply_vstack_claude(args),
        "apply_hstack" => execute_apply_hstack_claude(args),
        "apply_setdar" => execute_apply_setdar_claude(args),
        "apply_stereo3d" => execute_apply_stereo3d_claude(args),
        "apply_telecine" => execute_apply_telecine_claude(args),
        "apply_pullup" => execute_apply_pullup_claude(args),
        "select_thumbnail_frame" => execute_select_thumbnail_frame_claude(args),
        "apply_gaussian_blur" => execute_apply_gaussian_blur_claude(args),
        "apply_box_blur" => execute_apply_box_blur_claude(args),
        "apply_smart_blur" => execute_apply_smart_blur_claude(args),
        "add_film_grain" => execute_add_film_grain_claude(args),
        "apply_rotate_angle" => execute_apply_rotate_angle_claude(args),
        "apply_geq" => execute_apply_geq_claude(args),
        "apply_colorchannelmixer" => execute_apply_colorchannelmixer_claude(args),
        "apply_atadenoise" => execute_apply_atadenoise_claude(args),
        "apply_vaguedenoiser" => execute_apply_vaguedenoiser_claude(args),
        "apply_fftdnoiz" => execute_apply_fftdnoiz_claude(args),
        "generate_waveform_video" => execute_generate_waveform_video_claude(args),
        "apply_lut3d" => execute_apply_lut3d_claude(args),
        "measure_siti" => execute_measure_siti_claude(args),
        "create_test_pattern" => execute_create_test_pattern_claude(args),
        "apply_amplify" => execute_apply_amplify_claude(args),
        "select_frames" => execute_select_frames_claude(args),
        "posterize_video" => execute_posterize_video_claude(args),
        "solarize_video" => execute_solarize_video_claude(args),
        "apply_dilation" => execute_apply_dilation_claude(args),
        "apply_erosion" => execute_apply_erosion_claude(args),
        "apply_median_filter" => execute_apply_median_filter_claude(args),
        "apply_histogram_eq" => execute_apply_histogram_eq_claude(args),
        "apply_clahe" => execute_apply_clahe_claude(args),
        "apply_deblock" => execute_apply_deblock_claude(args),
        "adjust_hue_saturation" => execute_adjust_hue_saturation_claude(args),
        "apply_convolution" => execute_apply_convolution_claude(args),
        "apply_ffmpeg_filter" => execute_apply_ffmpeg_filter_claude(args).await,
        "apply_audio_ffmpeg_filter" => execute_apply_audio_ffmpeg_filter_claude(args).await,
        "reverse_audio" => execute_reverse_audio_claude(args),
        "blend_audio_streams" => execute_blend_audio_streams_claude(args),
        "measure_silence" => execute_measure_silence_claude(args),
        "measure_audio_spectrum" => execute_measure_audio_spectrum_claude(args),

        // ── Cloud Storage Tools ───────────────────────────────────────────
        "download_from_cloud" => execute_download_from_cloud_claude(args).await,

        // ── Workflow Recipes ──────────────────────────────────────────────
        "youtube_ready_export" => execute_youtube_ready_export_claude(args),
        "podcast_cleanup" => execute_podcast_cleanup_claude(args),
        "cinematic_grade" => execute_cinematic_grade_claude(args),
        "create_gif_workflow" => execute_create_gif_workflow_claude(args),
        "talking_head_cleanup" => execute_talking_head_cleanup_claude(args),
        "export_video" => execute_export_video_claude(args),
        "blender_generate_scene_type" => "blender_generate_scene_type is PERMANENTLY DISABLED (no GPU). Do NOT retry. Use hyperframes_render instead.".to_string(),
        "manim_execute_script" => "manim_execute_script is PERMANENTLY DISABLED on this deployment (no BlenderMCP backend). Do NOT retry. Convert your scene to an HTML/CSS composition and call hyperframes_render directly.".to_string(),
        "download_asset" => execute_download_asset_claude(args).await,

        _ => format!("❌ Unknown tool: {}", name),
    }
}

async fn execute_download_from_cloud_claude(args: &Value) -> String {
    let url = args["url"].as_str().unwrap_or("");
    let output_path = args["output_path"].as_str().unwrap_or("");
    if url.is_empty() || output_path.is_empty() {
        return "❌ Error: url and output_path are required".to_string();
    }
    let path = if output_path.starts_with("outputs/") {
        output_path.to_string()
    } else {
        format!("outputs/{}", output_path.trim_start_matches('/'))
    };
    match download_file_from_url(url, &path).await {
        Ok(()) => format!("✅ Downloaded to {path}"),
        Err(e) => format!("❌ Download failed: {e}"),
    }
}

/// Execute a tool by name with the provided arguments (for Gemini - uses HashMap)
pub async fn execute_tool_gemini(name: &str, args: &HashMap<String, Value>) -> String {
    match name {
        // Core operations
        "trim_video" => execute_trim_video_gemini(args),
        "merge_videos" => execute_merge_videos_gemini(args),
        "analyze_video" => execute_analyze_video_gemini(args),
        "split_video" => execute_split_video_gemini(args),

        // Visual effects
        "add_text_overlay" => execute_add_text_overlay_gemini(args),
        "apply_filter" => execute_apply_filter_gemini(args),
        "add_overlay" => execute_add_overlay_gemini(args),
        "adjust_color" => execute_adjust_color_gemini(args),
        "add_subtitles" => execute_add_subtitles_gemini(args),
        "add_transition" => execute_add_transition_gemini(args),
        "add_animated_text" => execute_add_animated_text_gemini(args),
        "apply_filter_chain" => execute_apply_filter_chain_gemini(args),
        "apply_audio_effect" => execute_apply_audio_effect_gemini(args),
        "deinterlace_video" => execute_deinterlace_video_gemini(args),
        "export_custom_quality" => execute_export_custom_quality_gemini(args),

        // Transform operations
        "resize_video" => execute_resize_video_gemini(args),
        "crop_video" => execute_crop_video_gemini(args),
        "rotate_video" => execute_rotate_video_gemini(args),
        "adjust_speed" => execute_adjust_speed_gemini(args),
        "flip_video" => execute_flip_video_gemini(args),
        "scale_video" => execute_scale_video_gemini(args),

        // Audio operations
        "extract_audio" => execute_extract_audio_gemini(args),
        "add_audio" => execute_add_audio_gemini(args),
        "adjust_volume" => execute_adjust_volume_gemini(args),
        "fade_audio" => execute_fade_audio_gemini(args),

        // Export operations
        "convert_format" => execute_convert_format_gemini(args),
        "compress_video" => execute_compress_video_gemini(args),
        "export_for_platform" => execute_export_for_platform_gemini(args),
        "create_thumbnail" => execute_create_thumbnail_gemini(args),
        "extract_frames" => execute_extract_frames_gemini(args),

        // Advanced operations
        "picture_in_picture" => execute_picture_in_picture_gemini(args),
        "chroma_key" => execute_chroma_key_gemini(args),
        "split_screen" => execute_split_screen_gemini(args),
        "stabilize_video" => execute_stabilize_video_gemini(args),

        // AI/Generation tools
        "pexels_search" => execute_pexels_search_gemini(args).await,
        "polyfork_search_assets" => {
            let args_json: Value = Value::Object(
                args.iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<serde_json::Map<String, Value>>(),
            );
            execute_polyfork_search(&args_json).await
        }
        "pexels_download_video" => execute_pexels_download_video_gemini(args).await,
        "pexels_download_photo" => execute_pexels_download_photo_gemini(args).await,
        "pexels_get_trending" => execute_pexels_get_trending_gemini(args).await,
        "pexels_get_curated" => execute_pexels_get_curated_gemini(args).await,
        "analyze_image" => execute_analyze_image_gemini(args).await,
        "generate_text_to_speech" => execute_generate_text_to_speech_placeholder_gemini(args).await,
        "generate_sound_effect" => execute_generate_sound_effect_placeholder_gemini(args).await,
        "generate_music" => execute_generate_music_placeholder_gemini(args).await,
        "add_voiceover_to_video" => execute_add_voiceover_placeholder_gemini(args).await,
        "transcribe_audio_url" => execute_transcribe_audio_url_placeholder_gemini(args).await,
        "generate_video_script" => execute_generate_video_script_gemini(args).await,
        "create_blank_video" => execute_create_blank_video_gemini(args),
        "generate_image" => execute_generate_image_gemini(args).await,
        "edit_image" => execute_edit_image_gemini(args).await,
        "browserbase_crawl_website" => execute_browserbase_crawl_website_gemini(args).await,
        "auto_generate_video" => execute_auto_generate_video_gemini(args).await,
        "generate_video_queries" => execute_generate_video_queries_gemini(args),
        "sketchfab_search" => execute_sketchfab_search_gemini(args).await,
        "sketchfab_get_model" => execute_sketchfab_get_model_gemini(args).await,
        "sketchfab_download" => execute_sketchfab_download_gemini(args).await,
        "analyze_pexels_thumbnail" => execute_analyze_pexels_thumbnail_gemini(args).await,
        "verify_clip_quality_tool" => execute_verify_clip_quality_tool_gemini(args),
        "run_video_qa" => execute_run_video_qa_gemini(args),
        "view_video" => execute_view_video_gemini(args).await,
        "review_video" => execute_review_video_gemini(args).await,
        "view_image" => execute_view_image_gemini(args).await,

        // Control tools
        "submit_final_answer" => execute_submit_final_answer_gemini(args),

        // New tools — Batch 1
        "create_thumbnail_hd" => execute_create_thumbnail_hd_gemini(args),
        "get_video_duration" => execute_get_video_duration_gemini(args),

        // New tools — Batch 2 Color Grading
        "adjust_hue" => execute_adjust_hue_gemini(args),
        "color_balance" => execute_color_balance_gemini(args),
        "normalize_video" => execute_normalize_video_gemini(args),
        "apply_lut" => execute_apply_lut_gemini(args),

        // New tools — Batch 3 Denoising & Sharpening
        "denoise_video" => execute_denoise_video_gemini(args),
        "unsharp_mask" => execute_unsharp_mask_gemini(args),
        "reduce_noise" => execute_reduce_noise_gemini(args),

        // New tools — Batch 4 Audio Processing
        "compress_audio" => execute_compress_audio_gemini(args),
        "normalize_audio" => execute_normalize_audio_gemini(args),
        "equalize_audio" => execute_equalize_audio_gemini(args),
        "gate_audio" => execute_gate_audio_gemini(args),
        "denoise_audio" => execute_denoise_audio_gemini(args),

        // New tools — Batch 5 Composition & Layout
        "pad_video" => execute_pad_video_gemini(args),
        "blend_videos" => execute_blend_videos_gemini(args),
        "stack_videos" => execute_stack_videos_gemini(args),
        "add_vignette" => execute_add_vignette_gemini(args),
        "draw_box" => execute_draw_box_gemini(args),

        // New tools — Batch 6 Motion, Time & Frame
        "reverse_video" => execute_reverse_video_gemini(args),
        "loop_video" => execute_loop_video_gemini(args),
        "zoompan" => execute_zoompan_gemini(args),
        "minterpolate" => execute_minterpolate_gemini(args),

        // New tools — Batch 7 Media Analysis
        "detect_scene_changes" => execute_detect_scene_changes_gemini(args),
        "measure_loudness" => execute_measure_loudness_gemini(args),
        "detect_silence" => execute_detect_silence_gemini(args),

        // New tools — Batch 8 Advanced Color Grading
        "adjust_curves" => execute_adjust_curves_gemini(args),
        "adjust_levels" => execute_adjust_levels_gemini(args),
        "split_tone" => execute_split_tone_gemini(args),
        "convert_colorspace" => execute_convert_colorspace_gemini(args),
        "apply_tonemap" => execute_apply_tonemap_gemini(args),

        // New tools — Batch 9 Audio Tone Shaping
        "filter_highpass" => execute_filter_highpass_gemini(args),
        "filter_lowpass" => execute_filter_lowpass_gemini(args),
        "adjust_bass" => execute_adjust_bass_gemini(args),
        "adjust_treble" => execute_adjust_treble_gemini(args),
        "audio_compand" => execute_audio_compand_gemini(args),
        "add_audio_delay" => execute_add_audio_delay_gemini(args),
        "add_phaser" => execute_add_phaser_gemini(args),

        // New tools — Batch 10 Audio Restoration
        "remove_clicks" => execute_remove_clicks_gemini(args),
        "restore_clipping" => execute_restore_clipping_gemini(args),
        "remove_silence" => execute_remove_silence_gemini(args),

        // New tools — Batch 11 Quality Metrics
        "compare_ssim" => execute_compare_ssim_gemini(args),
        "compare_psnr" => execute_compare_psnr_gemini(args),
        "analyze_audio_stats" => execute_analyze_audio_stats_gemini(args),
        "analyze_video_signal" => execute_analyze_video_signal_gemini(args),

        // New tools — Batch 12 Geometric Transforms
        "correct_perspective" => execute_correct_perspective_gemini(args),
        "correct_lens" => execute_correct_lens_gemini(args),
        "apply_shear" => execute_apply_shear_gemini(args),

        // New tools — Batch 13 Temporal Frame Effects
        "blend_frames" => execute_blend_frames_gemini(args),
        "temporal_median" => execute_temporal_median_gemini(args),
        "convert_framerate" => execute_convert_framerate_gemini(args),
        "tile_frames" => execute_tile_frames_gemini(args),

        // New tools — Batch 14 Spatial Audio
        "adjust_stereo_width" => execute_adjust_stereo_width_gemini(args),
        "apply_stereo_widen" => execute_apply_stereo_widen_gemini(args),
        "mix_audio_channels" => execute_mix_audio_channels_gemini(args),

        // Phase D — Professional Finishing
        "adjust_color_temperature" => execute_adjust_color_temperature_gemini(args),
        "adjust_vibrance" => execute_adjust_vibrance_gemini(args),
        "remove_flicker" => execute_remove_flicker_gemini(args),
        "denoise_video_bm3d" => execute_denoise_video_bm3d_gemini(args),
        "deshake_video" => execute_deshake_video_gemini(args),
        "measure_lufs" => execute_measure_lufs_gemini(args),
        "parametric_eq" => execute_parametric_eq_gemini(args),
        "audio_limiter" => execute_audio_limiter_gemini(args),
        "reduce_sibilance" => execute_reduce_sibilance_gemini(args),
        "denoise_speech_rnn" => execute_denoise_speech_rnn_gemini(args),

        // Phase E — Vectorscope, Waveform, Grid, LumaKey, Binaural, Modulation
        "analyze_vectorscope" => execute_analyze_vectorscope_gemini(args),
        "analyze_waveform" => execute_analyze_waveform_gemini(args),
        "draw_grid" => execute_draw_grid_gemini(args),
        "grid_stack_videos" => execute_grid_stack_videos_gemini(args),
        "luma_key" => execute_luma_key_gemini(args),
        "render_binaural" => execute_render_binaural_gemini(args),
        "add_vibrato" => execute_add_vibrato_gemini(args),
        "add_tremolo" => execute_add_tremolo_gemini(args),
        "add_flanger" => execute_add_flanger_gemini(args),
        "denoise_audio_nlm" => execute_denoise_audio_nlm_gemini(args),

        // Phase F — Niche/Specialised
        "displace_video" => execute_displace_video_gemini(args),
        "decimate_frames" => execute_decimate_frames_gemini(args),
        "denoise_video_owden" => execute_denoise_video_owden_gemini(args),
        "despill_video" => execute_despill_video_gemini(args),
        "remap_pixels" => execute_remap_pixels_gemini(args),
        "adjust_exposure" => execute_adjust_exposure_gemini(args),
        "measure_vmaf" => execute_measure_vmaf_gemini(args),
        "shift_audio_frequency" => execute_shift_audio_frequency_gemini(args),
        "apply_audio_pulsator" => execute_apply_audio_pulsator_gemini(args),
        "enhance_dialogue" => execute_enhance_dialogue_gemini(args),
        "split_audio_channels" => execute_split_audio_channels_gemini(args),
        "map_audio_channels" => execute_map_audio_channels_gemini(args),
        "merge_audio_inputs" => execute_merge_audio_inputs_gemini(args),
        "apply_crossfeed" => execute_apply_crossfeed_gemini(args),
        "apply_extrastereo" => execute_apply_extrastereo_gemini(args),
        "apply_firequalizer" => execute_apply_firequalizer_gemini(args),
        "apply_biquad" => execute_apply_biquad_gemini(args),
        "filter_bandpass" => execute_filter_bandpass_gemini(args),
        "filter_bandreject" => execute_filter_bandreject_gemini(args),
        "boost_sub_bass" => execute_boost_sub_bass_gemini(args),
        "detect_objects_dnn" => execute_detect_objects_dnn_gemini(args),
        "classify_frames_dnn" => execute_classify_frames_dnn_gemini(args),
        "upscale_super_resolution" => execute_upscale_super_resolution_gemini(args),
        "remove_rain_ai" => execute_remove_rain_ai_gemini(args),
        "detect_frozen_frames" => execute_detect_frozen_frames_gemini(args),
        "apply_edgedetect" => execute_apply_edgedetect_gemini(args),
        "zoom_pan" => execute_zoom_pan_gemini(args),
        "chromatic_aberration" => execute_chromatic_aberration_gemini(args),
        "temporal_blend" => execute_temporal_blend_gemini(args),
        "motion_interpolate" => execute_motion_interpolate_gemini(args),
        "correct_lens_simple" => execute_correct_lens_simple_gemini(args),
        "deinterlace_yadif" => execute_deinterlace_yadif_gemini(args),
        "correct_perspective_linear" => execute_correct_perspective_linear_gemini(args),
        "colorize_video" => execute_colorize_video_gemini(args),
        "denoise_hqdn3d" => execute_denoise_hqdn3d_gemini(args),
        "add_echo" => execute_add_echo_gemini(args),
        "noise_gate" => execute_noise_gate_gemini(args),
        "compress_dynamics" => execute_compress_dynamics_gemini(args),
        "add_chorus" => execute_add_chorus_gemini(args),
        "widen_stereo" => execute_widen_stereo_gemini(args),
        "normalize_speech" => execute_normalize_speech_gemini(args),
        "remove_silence_simple" => execute_remove_silence_simple_gemini(args),
        "soft_clip_audio" => execute_soft_clip_audio_gemini(args),
        "segment_video" => execute_segment_video_gemini(args),
        "pad_video_time" => execute_pad_video_time_gemini(args),
        "encode_vp9" => execute_encode_vp9_gemini(args),
        "encode_av1" => execute_encode_av1_gemini(args),
        "encode_hevc" => execute_encode_hevc_gemini(args),
        "encode_opus" => execute_encode_opus_gemini(args),
        "encode_hdr10" => execute_encode_hdr10_gemini(args),
        "encode_nvenc" => execute_encode_nvenc_gemini(args),
        "encode_vaapi" => execute_encode_vaapi_gemini(args),
        "encode_qsv" => execute_encode_qsv_gemini(args),
        "encode_prores" => execute_encode_prores_gemini(args),
        "encode_dnxhd" => execute_encode_dnxhd_gemini(args),
        "encode_gif" => execute_encode_gif_gemini(args),
        "encode_webm" => execute_encode_webm_gemini(args),
        "stabilize_video_2pass" => execute_stabilize_video_2pass_gemini(args),
        "apply_lut_rgb" => execute_apply_lut_rgb_gemini(args),
        "apply_hsvhold" => execute_apply_hsvhold_gemini(args),
        "convert_pixel_format" => execute_convert_pixel_format_gemini(args),
        "apply_setsar" => execute_apply_setsar_gemini(args),
        "apply_random_frames" => execute_apply_random_frames_gemini(args),
        "visualize_cqt" => execute_visualize_cqt_gemini(args),
        "visualize_frequencies" => execute_visualize_frequencies_gemini(args),
        "apply_audio_iir" => execute_apply_audio_iir_gemini(args),
        "apply_audio_expression" => execute_apply_audio_expression_gemini(args),
        "convert_audio_format" => execute_convert_audio_format_gemini(args),
        "apply_cross_correlate" => execute_apply_cross_correlate_gemini(args),
        "apply_audio_multiply" => execute_apply_audio_multiply_gemini(args),
        "apply_audio_contrast" => execute_apply_audio_contrast_gemini(args),
        "decode_hdcd" => execute_decode_hdcd_gemini(args),
        "scale_to_reference" => execute_scale_to_reference_gemini(args),
        "apply_fieldorder" => execute_apply_fieldorder_gemini(args),
        "optimize_gif_palette" => execute_optimize_gif_palette_gemini(args),
        "apply_hsv_key" => execute_apply_hsv_key_gemini(args),
        "apply_lut_yuv" => execute_apply_lut_yuv_gemini(args),
        "apply_freezeframes" => execute_apply_freezeframes_gemini(args),
        "draw_signal_graph" => execute_draw_signal_graph_gemini(args),
        "measure_video_entropy" => execute_measure_video_entropy_gemini(args),
        "apply_compensation_delay" => execute_apply_compensation_delay_gemini(args),
        "apply_earwax" => execute_apply_earwax_gemini(args),
        "apply_allpass_filter" => execute_apply_allpass_filter_gemini(args),
        "apply_highshelf" => execute_apply_highshelf_gemini(args),
        "apply_lowshelf" => execute_apply_lowshelf_gemini(args),
        "apply_surround_upmix" => execute_apply_surround_upmix_gemini(args),
        "detect_volume_levels" => execute_detect_volume_levels_gemini(args),
        "extract_alpha_channel" => execute_extract_alpha_channel_gemini(args),
        "merge_alpha_channel" => execute_merge_alpha_channel_gemini(args),
        "apply_framestep" => execute_apply_framestep_gemini(args),
        "apply_swaprect" => execute_apply_swaprect_gemini(args),
        "apply_fillborders" => execute_apply_fillborders_gemini(args),
        "apply_chromanr" => execute_apply_chromanr_gemini(args),
        "apply_weave" => execute_apply_weave_gemini(args),
        "apply_interlace" => execute_apply_interlace_gemini(args),
        "denoise_audio_fft" => execute_denoise_audio_fft_gemini(args),
        "loop_audio" => execute_loop_audio_gemini(args),
        "apply_dc_shift" => execute_apply_dc_shift_gemini(args),
        "measure_dynamic_range" => execute_measure_dynamic_range_gemini(args),
        "apply_single_eq_band" => execute_apply_single_eq_band_gemini(args),
        "apply_stereotools" => execute_apply_stereotools_gemini(args),
        "apply_asetrate" => execute_apply_asetrate_gemini(args),
        "apply_xfade_transition" => execute_apply_xfade_transition_gemini(args),
        "apply_color_key" => execute_apply_color_key_gemini(args),
        "apply_monochrome" => execute_apply_monochrome_gemini(args),
        "apply_maskedmerge" => execute_apply_maskedmerge_gemini(args),
        "convert_360_video" => execute_convert_360_video_gemini(args),
        "fix_banding" => execute_fix_banding_gemini(args),
        "apply_greyedge" => execute_apply_greyedge_gemini(args),
        "apply_fade_video" => execute_apply_fade_video_gemini(args),
        "normalize_loudness" => execute_normalize_loudness_gemini(args),
        "dynamic_audio_normalize" => execute_dynamic_audio_normalize_gemini(args),
        "resample_audio" => execute_resample_audio_gemini(args),
        "trim_audio" => execute_trim_audio_gemini(args),
        "apply_crystalizer" => execute_apply_crystalizer_gemini(args),
        "multiband_compress" => execute_multiband_compress_gemini(args),
        "apply_super_equalizer" => execute_apply_super_equalizer_gemini(args),
        "apply_colormatrix" => execute_apply_colormatrix_gemini(args),
        "apply_chromashift" => execute_apply_chromashift_gemini(args),
        "apply_cas" => execute_apply_cas_gemini(args),
        "apply_nlmeans_video" => execute_apply_nlmeans_video_gemini(args),
        "apply_spp" => execute_apply_spp_gemini(args),
        "apply_pp" => execute_apply_pp_gemini(args),
        "apply_mestimate" => execute_apply_mestimate_gemini(args),
        "apply_midequalizer" => execute_apply_midequalizer_gemini(args),
        "apply_median_spatial" => execute_apply_median_spatial_gemini(args),
        "apply_acrusher" => execute_apply_acrusher_gemini(args),
        "apply_atempo" => execute_apply_atempo_gemini(args),
        "apply_asetnsamples" => execute_apply_asetnsamples_gemini(args),
        "apply_apad" => execute_apply_apad_gemini(args),
        "apply_asubcut" => execute_apply_asubcut_gemini(args),
        "apply_asupercut" => execute_apply_asupercut_gemini(args),
        "apply_threshold" => execute_apply_threshold_gemini(args),
        "apply_maskedclamp" => execute_apply_maskedclamp_gemini(args),
        "apply_roberts" => execute_apply_roberts_gemini(args),
        "apply_sobel" => execute_apply_sobel_gemini(args),
        "apply_prewitt" => execute_apply_prewitt_gemini(args),
        "apply_kirsch" => execute_apply_kirsch_gemini(args),
        "apply_video_limiter" => execute_apply_video_limiter_gemini(args),
        "apply_bilateral" => execute_apply_bilateral_gemini(args),
        "apply_unsharp_mask" => execute_apply_unsharp_mask_gemini(args),
        "apply_lagfun" => execute_apply_lagfun_gemini(args),
        "apply_tinterlace" => execute_apply_tinterlace_gemini(args),
        "apply_datascope" => execute_apply_datascope_gemini(args),
        "apply_fspp" => execute_apply_fspp_gemini(args),
        "apply_haas" => execute_apply_haas_gemini(args),
        "apply_aemphasis" => execute_apply_aemphasis_gemini(args),
        "apply_negate" => execute_apply_negate_gemini(args),
        "apply_pixelize" => execute_apply_pixelize_gemini(args),
        "apply_colorlevels" => execute_apply_colorlevels_gemini(args),
        "apply_pseudocolor" => execute_apply_pseudocolor_gemini(args),
        "apply_colorhold" => execute_apply_colorhold_gemini(args),
        "apply_shuffleplanes" => execute_apply_shuffleplanes_gemini(args),
        "detect_black_frames" => execute_detect_black_frames_gemini(args),
        "detect_interlace_type" => execute_detect_interlace_type_gemini(args),
        "apply_vstack" => execute_apply_vstack_gemini(args),
        "apply_hstack" => execute_apply_hstack_gemini(args),
        "apply_setdar" => execute_apply_setdar_gemini(args),
        "apply_stereo3d" => execute_apply_stereo3d_gemini(args),
        "apply_telecine" => execute_apply_telecine_gemini(args),
        "apply_pullup" => execute_apply_pullup_gemini(args),
        "select_thumbnail_frame" => execute_select_thumbnail_frame_gemini(args),
        "apply_gaussian_blur" => execute_apply_gaussian_blur_gemini(args),
        "apply_box_blur" => execute_apply_box_blur_gemini(args),
        "apply_smart_blur" => execute_apply_smart_blur_gemini(args),
        "add_film_grain" => execute_add_film_grain_gemini(args),
        "apply_rotate_angle" => execute_apply_rotate_angle_gemini(args),
        "apply_geq" => execute_apply_geq_gemini(args),
        "apply_colorchannelmixer" => execute_apply_colorchannelmixer_gemini(args),
        "apply_atadenoise" => execute_apply_atadenoise_gemini(args),
        "apply_vaguedenoiser" => execute_apply_vaguedenoiser_gemini(args),
        "apply_fftdnoiz" => execute_apply_fftdnoiz_gemini(args),
        "generate_waveform_video" => execute_generate_waveform_video_gemini(args),
        "apply_lut3d" => execute_apply_lut3d_gemini(args),
        "measure_siti" => execute_measure_siti_gemini(args),
        "create_test_pattern" => execute_create_test_pattern_gemini(args),
        "apply_amplify" => execute_apply_amplify_gemini(args),
        "select_frames" => execute_select_frames_gemini(args),
        "posterize_video" => execute_posterize_video_gemini(args),
        "solarize_video" => execute_solarize_video_gemini(args),
        "apply_dilation" => execute_apply_dilation_gemini(args),
        "apply_erosion" => execute_apply_erosion_gemini(args),
        "apply_median_filter" => execute_apply_median_filter_gemini(args),
        "apply_histogram_eq" => execute_apply_histogram_eq_gemini(args),
        "apply_clahe" => execute_apply_clahe_gemini(args),
        "apply_deblock" => execute_apply_deblock_gemini(args),
        "adjust_hue_saturation" => execute_adjust_hue_saturation_gemini(args),
        "apply_convolution" => execute_apply_convolution_gemini(args),
        "apply_ffmpeg_filter" => execute_apply_ffmpeg_filter_gemini(args).await,
        "apply_audio_ffmpeg_filter" => execute_apply_audio_ffmpeg_filter_gemini(args).await,
        "reverse_audio" => execute_reverse_audio_gemini(args),
        "blend_audio_streams" => execute_blend_audio_streams_gemini(args),
        "measure_silence" => execute_measure_silence_gemini(args),
        "measure_audio_spectrum" => execute_measure_audio_spectrum_gemini(args),

        // ── Cloud Storage Tools ───────────────────────────────────────────
        "download_from_cloud" => execute_download_from_cloud_gemini(args).await,

        // ── Workflow Recipes ──────────────────────────────────────────────
        "youtube_ready_export" => execute_youtube_ready_export_gemini(args),
        "podcast_cleanup" => execute_podcast_cleanup_gemini(args),
        "cinematic_grade" => execute_cinematic_grade_gemini(args),
        "create_gif_workflow" => execute_create_gif_workflow_gemini(args),
        "talking_head_cleanup" => execute_talking_head_cleanup_gemini(args),
        "export_video" => execute_export_video_gemini(args),
        "blender_generate_scene_type" => "blender_generate_scene_type is PERMANENTLY DISABLED (no GPU). Do NOT retry. Use hyperframes_render instead.".to_string(),
        "manim_execute_script" => "manim_execute_script is PERMANENTLY DISABLED. Do NOT retry. Use hyperframes_render with an HTML/CSS composition instead.".to_string(),
        "download_asset" => execute_download_asset_gemini(args).await,

        _ => format!("❌ Unknown tool: {}", name),
    }
}

async fn execute_download_from_cloud_gemini(args: &HashMap<String, Value>) -> String {
    let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let output_path = args
        .get("output_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if url.is_empty() || output_path.is_empty() {
        return "❌ Error: url and output_path are required".to_string();
    }
    let path = if output_path.starts_with("outputs/") {
        output_path.to_string()
    } else {
        format!("outputs/{}", output_path.trim_start_matches('/'))
    };
    match download_file_from_url(url, &path).await {
        Ok(()) => format!("✅ Downloaded to {path}"),
        Err(e) => format!("❌ Download failed: {e}"),
    }
}

// Helper function to download file from URL
async fn download_file_from_url(url: &str, output_path: &str) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300)) // hard cap: hung calls previously wedged pipeline workers
        .build()
        .unwrap_or_default();

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed to send request: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("HTTP error: {}", response.status()));
    }

    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Failed to read response body: {}", e))?;

    let mut file = File::create(output_path)
        .await
        .map_err(|e| format!("Failed to create file: {}", e))?;

    file.write_all(&bytes)
        .await
        .map_err(|e| format!("Failed to write file: {}", e))?;

    Ok(())
}

// ============================================================================
// CLAUDE TOOL EXECUTORS (args: &Value)
// ============================================================================

fn execute_trim_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let start = args["start_seconds"].as_f64().unwrap_or(0.0);
    let end = args["end_seconds"].as_f64().unwrap_or(0.0);
    crate::core::trim_video(input, &output, start, end).unwrap_or_else(|e| e)
}

fn execute_merge_videos_claude(args: &Value) -> String {
    let input_files: Vec<String> = args["input_files"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::core::merge_videos(&input_files, &output).unwrap_or_else(|e| e)
}

fn execute_analyze_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    match crate::core::analyze_video(input) {
        Ok(metadata) => serde_json::to_string_pretty(&metadata)
            .unwrap_or_else(|_| "Failed to serialize metadata".to_string()),
        Err(e) => e,
    }
}

fn execute_split_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_prefix = args["output_prefix"].as_str().unwrap_or("");
    let segment_duration = args["segment_duration"].as_f64().unwrap_or(10.0);
    crate::core::split_video(input, output_prefix, segment_duration).unwrap_or_else(|e| e)
}

fn execute_add_text_overlay_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let text = args["text"].as_str().unwrap_or("");
    let x = &args["x"].as_u64().unwrap_or(960).to_string();
    let y = &args["y"].as_u64().unwrap_or(540).to_string();
    let font_file = args
        .get("font_file")
        .and_then(|v| v.as_str())
        .unwrap_or("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf");
    let font_size = args.get("font_size").and_then(|v| v.as_u64()).unwrap_or(48) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white");
    let start_time = args
        .get("start_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let end_time = args
        .get("end_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(999999.0);
    crate::visual::add_text_overlay(
        input, &output, text, x, y, font_file, font_size, color, start_time, end_time,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_filter_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let filter = args["filter_type"].as_str().unwrap_or("");
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::apply_filter(input, &output, filter, intensity).unwrap_or_else(|e| e)
}

fn execute_add_overlay_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let overlay = args["overlay_file"].as_str().unwrap_or("");
    let x = args["x"].as_u64().unwrap_or(0) as u32;
    let y = args["y"].as_u64().unwrap_or(0) as u32;
    crate::visual::add_overlay(input, overlay, &output, x, y).unwrap_or_else(|e| e)
}

fn execute_adjust_color_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let brightness = args
        .get("brightness")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let contrast = args.get("contrast").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    // Note: hue is not supported by adjust_color function (only brightness, contrast, saturation)
    crate::visual::adjust_color(input, &output, brightness, contrast, saturation)
        .unwrap_or_else(|e| e)
}

fn execute_add_subtitles_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let subtitle_text = args["subtitle_text"].as_str().unwrap_or("");
    // Note: add_subtitles only takes (input, subtitle, output) - font_size and color not supported
    crate::visual::add_subtitles(input, subtitle_text, &output).unwrap_or_else(|e| e)
}

fn execute_resize_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args["width"].as_u64().unwrap_or(1920) as u32;
    let height = args["height"].as_u64().unwrap_or(1080) as u32;
    crate::transform::resize_video(input, &output, width, height).unwrap_or_else(|e| e)
}

fn execute_crop_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x = args["x"].as_u64().unwrap_or(0) as u32;
    let y = args["y"].as_u64().unwrap_or(0) as u32;
    let width = args["width"].as_u64().unwrap_or(1920) as u32;
    let height = args["height"].as_u64().unwrap_or(1080) as u32;
    crate::transform::crop_video(input, &output, width, height, x, y).unwrap_or_else(|e| e)
}

fn execute_rotate_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let degrees = args["degrees"].as_f64().unwrap_or(0.0);
    let angle_str = format!("{}", degrees as i32);
    crate::transform::rotate_video(input, &output, &angle_str).unwrap_or_else(|e| e)
}

fn execute_adjust_speed_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let speed_factor = args["speed_factor"].as_f64().unwrap_or(1.0);
    crate::transform::adjust_speed(input, &output, speed_factor).unwrap_or_else(|e| e)
}

fn execute_flip_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let direction = args["direction"].as_str().unwrap_or("horizontal");
    crate::transform::flip_video(input, &output, direction).unwrap_or_else(|e| e)
}

fn execute_scale_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let scale_factor = args["scale_factor"].as_f64().unwrap_or(1.0);
    let algorithm = "bicubic"; // Default scaling algorithm
    crate::transform::scale_video(input, &output, scale_factor, algorithm).unwrap_or_else(|e| e)
}

fn execute_extract_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let format = args["format"].as_str().unwrap_or("mp3");
    crate::audio::extract_audio(input, &output, format).unwrap_or_else(|e| e)
}

/// Resolve a file path: if it's a cloud URL, download to /tmp first.
fn resolve_local_path(path: &str) -> String {
    if path.is_empty() || !path.starts_with("http") {
        return path.to_string();
    }
    let raw_name = path
        .split('/')
        .last()
        .unwrap_or("downloaded")
        .split('?')
        .next()
        .unwrap_or("downloaded");
    let safe_name: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Use a dedicated directory so cleanup is targeted (not /tmp broadly).
    let _ = std::fs::create_dir_all("/tmp/vs_dl");
    // Hash the FULL url into the filename: two different files both named
    // narration.mp3 (different workflows) must not overwrite each other.
    let local = format!(
        "/tmp/vs_dl/{}_{}",
        short_hash(path),
        if safe_name.is_empty() {
            "downloaded"
        } else {
            &safe_name
        }
    );
    if std::path::Path::new(&local).exists() {
        // A previous failed curl may have left a zero/partial file.
        if std::fs::metadata(&local)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            return local;
        }
        let _ = std::fs::remove_file(&local);
    }
    let status = StdCommand::new("curl")
        .args([
            "-sSL",
            "--fail",
            "--max-time",
            "300",
            "--connect-timeout",
            "15",
            "--retry",
            "2",
            "--retry-delay",
            "2",
            "-o",
            &local,
            path,
        ])
        .status();
    match status {
        Ok(s)
            if s.success()
                && std::fs::metadata(&local)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false) =>
        {
            local
        }
        _ => {
            let _ = std::fs::remove_file(&local);
            path.to_string()
        }
    }
}

/// The model often passes a guessed local filename to add_audio even though
/// hyperframes_render returns a cloud URL per scene. Recover deterministically:
/// stitch every rendered scene of this workflow in creation order, then mux.
async fn resolve_add_audio_input(
    input: &str,
    ctx: &ToolExecutionContext,
) -> Result<String, String> {
    let resolved = resolve_local_path(input);
    if Path::new(&resolved).exists()
        && std::fs::metadata(&resolved)
            .map(|m| m.len() > 10_000)
            .unwrap_or(false)
        && crate::core::analyze_video(&resolved)
            .map(|m| m.has_video)
            .unwrap_or(false)
    {
        return Ok(resolved);
    }
    let Some(wid) = ctx.workflow_id else {
        return Err(format!("input file does not exist: {input}"));
    };
    let urls: Vec<String> = sqlx::query_scalar(
        "SELECT storage_url FROM workflow_artifacts
          WHERE workflow_id = $1 AND artifact_type = 'video_url'
            AND stage LIKE 'render:%'
            AND storage_url IS NOT NULL
          ORDER BY created_at ASC, stage ASC",
    )
    .bind(wid)
    .fetch_all(&ctx.app_state.db_pool)
    .await
    .map_err(|e| format!("failed to load rendered scenes: {e}"))?;
    let mut clips = Vec::new();
    for url in urls {
        if !presigned_url_alive(&url) {
            continue;
        }
        let local = resolve_local_path(&url);
        if Path::new(&local).exists()
            && std::fs::metadata(&local)
                .map(|m| m.len() > 10_000)
                .unwrap_or(false)
            && crate::core::analyze_video(&local)
                .map(|m| m.has_video)
                .unwrap_or(false)
            && !clips.contains(&local)
        {
            clips.push(local);
        }
    }
    if clips.is_empty() {
        return Err(format!(
            "input file does not exist and no rendered scene is available: {input}"
        ));
    }
    if clips.len() == 1 {
        tracing::warn!(workflow_id = %wid, "add_audio recovered the only rendered scene as input");
        return Ok(clips.remove(0));
    }
    let merged = format!("/tmp/vs_dl/agentic_{wid}_scenes_merged.mp4");
    crate::core::merge_videos(&clips, &merged).map_err(|e| format!("scene merge failed: {e}"))?;
    tracing::warn!(workflow_id = %wid, clips = clips.len(), "add_audio recovered by stitching rendered scenes");
    Ok(merged)
}

async fn hf_resolve_audio_path(raw: &str, ctx: &ToolExecutionContext) -> String {
    let path = resolve_local_path(raw);
    if Path::new(&path).exists()
        && std::fs::metadata(&path)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
        return path;
    }
    if let Some(wid) = ctx.workflow_id {
        if let Ok(Some(url)) = sqlx::query_scalar::<_, String>(
            "SELECT storage_url FROM workflow_artifacts
              WHERE workflow_id = $1 AND artifact_type = 'audio_url'
                AND storage_url IS NOT NULL
              ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(wid)
        .fetch_optional(&ctx.app_state.db_pool)
        .await
        {
            return resolve_local_path(&url);
        }
    }
    path
}

fn hf_default_mux_output(ctx: &ToolExecutionContext) -> String {
    let parts: Vec<&str> = ctx.session_id.split('-').collect();
    if parts.len() >= 7 {
        format!(
            "outputs/agentic_{}/output.mp4",
            parts[1..parts.len() - 1].join("-")
        )
    } else if let Some(wid) = ctx.workflow_id {
        format!("outputs/agentic_{wid}/output.mp4")
    } else {
        "outputs/agentic_output.mp4".to_string()
    }
}

/// Persist the muxed deliverable as a first-class cloud artifact. Without this
/// the model only saw a local path, then submitted narration.mp3, and the
/// pipeline published an audio-only file that failed the video-stream guard.
async fn hf_persist_muxed_audio(
    output: String,
    input: &str,
    audio: &str,
    ctx: &ToolExecutionContext,
) -> String {
    let meta = match crate::core::analyze_video(&output) {
        Ok(meta) => meta,
        Err(e) => return format!("❌ add_audio failed: muxed file cannot be probed: {e}"),
    };
    if !meta.has_video {
        return "❌ add_audio failed: muxed output has NO video stream (input_file was audio or invalid). Pass the rendered .mp4 as input_file.".to_string();
    }
    if !meta.has_audio {
        return "❌ add_audio failed: muxed output has NO audio stream (audio_file missing or invalid).".to_string();
    }
    let url = match crate::cloud_storage::upload_local_file_to_cloud(
        &output,
        "video/mp4",
        ctx.user_id.unwrap_or(0),
        &ctx.session_id,
        ctx.workflow_id,
        &ctx.app_state,
    )
    .await
    {
        Ok(url) => url,
        Err(e) => return format!("❌ add_audio failed: cloud upload failed: {e}"),
    };
    if let Some(wid) = ctx.workflow_id {
        crate::services::workflow_artifact::WorkflowArtifact::save(
            &ctx.app_state.db_pool,
            wid,
            "mux",
            "video_url",
            None,
            Some(&url),
            Some("cloud"),
            &serde_json::json!({
                "input": input,
                "audio": audio,
                "duration_seconds": meta.duration_seconds,
            }),
        )
        .await;
        tracing::info!(workflow_id = %wid, %url, "💾 Saved muxed video artifact");
    }
    format!(
        "✅ Audio muxed into video: {url}\nLocal path: {output}\nNEXT: call review_video, then submit_final_answer with this .mp4 URL."
    )
}

async fn execute_add_audio_with_state_claude(args: &Value, ctx: &ToolExecutionContext) -> String {
    let input_raw = args["input_file"].as_str().unwrap_or("");
    let input = match resolve_add_audio_input(input_raw, ctx).await {
        Ok(path) => path,
        Err(error) => return format!("❌ add_audio failed: {error}"),
    };
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = if output_raw.is_empty() || output_raw.starts_with("http") {
        hf_default_mux_output(ctx)
    } else {
        ensure_outputs_directory(output_raw)
    };
    let audio_file = hf_resolve_audio_path(args["audio_file"].as_str().unwrap_or(""), ctx).await;
    match crate::audio::add_audio(&input, &audio_file, &output) {
        Ok(_) => hf_persist_muxed_audio(output, &input, &audio_file, ctx).await,
        Err(e) => format!("❌ add_audio failed: {e}"),
    }
}

async fn execute_add_audio_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let input_raw = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input = match resolve_add_audio_input(input_raw, ctx).await {
        Ok(path) => path,
        Err(error) => return format!("❌ add_audio failed: {error}"),
    };
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = if output_raw.is_empty() || output_raw.starts_with("http") {
        hf_default_mux_output(ctx)
    } else {
        ensure_outputs_directory(output_raw)
    };
    let audio_file = hf_resolve_audio_path(
        args.get("audio_file")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        ctx,
    )
    .await;
    match crate::audio::add_audio(&input, &audio_file, &output) {
        Ok(_) => hf_persist_muxed_audio(output, &input, &audio_file, ctx).await,
        Err(e) => format!("❌ add_audio failed: {e}"),
    }
}

fn execute_add_audio_claude(args: &Value) -> String {
    let input = resolve_local_path(args["input_file"].as_str().unwrap_or(""));
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let audio_file = resolve_local_path(args["audio_file"].as_str().unwrap_or(""));
    crate::audio::add_audio(&input, &audio_file, &output)
        .unwrap_or_else(|e| format!("add_audio failed: {}", e))
}

fn execute_adjust_volume_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let volume_factor = args["volume_factor"].as_f64().unwrap_or(1.0);
    crate::audio::adjust_volume(input, &output, volume_factor).unwrap_or_else(|e| e)
}

fn execute_fade_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fade_in_duration = args["fade_in_duration"].as_f64().unwrap_or(0.0);
    let fade_out_duration = args["fade_out_duration"].as_f64().unwrap_or(0.0);
    // fade_audio requires total duration as 5th parameter - use analyze_video to get it or estimate
    let duration = 60.0; // Default estimate - ideally should analyze video first
    crate::audio::fade_audio(
        input,
        &output,
        fade_in_duration,
        fade_out_duration,
        duration,
    )
    .unwrap_or_else(|e| e)
}

fn execute_add_transition_claude(args: &Value) -> String {
    let input1 = args["input_file1"].as_str().unwrap_or("");
    let input2 = args["input_file2"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let transition_type = args["transition_type"].as_str().unwrap_or("fade");
    let duration = args["duration_seconds"].as_f64().unwrap_or(1.0);
    let offset = args["offset_seconds"].as_f64().unwrap_or(0.0);
    crate::visual::add_transition(input1, input2, &output, transition_type, duration, offset)
        .unwrap_or_else(|e| e)
}

fn execute_add_animated_text_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let text = args["text"].as_str().unwrap_or("");
    let animation_type = args["animation_type"].as_str().unwrap_or("fade_in");
    let start_time = args["start_time"].as_f64().unwrap_or(0.0);
    let duration = args["duration"].as_f64().unwrap_or(3.0);
    crate::visual::add_animated_text(input, &output, text, animation_type, start_time, duration)
        .unwrap_or_else(|e| e)
}

fn execute_apply_filter_chain_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let filters: Vec<(String, serde_json::Value)> = args["filters"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .filter_map(|f| {
            let name = f["name"].as_str()?.to_string();
            let value = f["value"].clone();
            Some((name, value))
        })
        .collect();
    crate::visual::apply_filter_chain(input, &output, &filters).unwrap_or_else(|e| e)
}

fn execute_apply_audio_effect_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let effect = args["effect"].as_str().unwrap_or("echo");
    let intensity = args["intensity"].as_f64().unwrap_or(0.5);
    crate::audio::apply_audio_effect(input, &output, effect, intensity).unwrap_or_else(|e| e)
}

fn execute_deinterlace_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args["mode"].as_str().unwrap_or("0");
    crate::transform::deinterlace_video(input, &output, mode).unwrap_or_else(|e| e)
}

fn execute_export_custom_quality_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args["quality"].as_str().unwrap_or("medium");
    let resolution = match (args["width"].as_u64(), args["height"].as_u64()) {
        (Some(w), Some(h)) => Some((w as u32, h as u32)),
        _ => None,
    };
    let bitrate = args["bitrate_kbps"].as_u64().map(|b| b as u32);
    crate::export::export_custom_quality(input, &output, quality, resolution, bitrate)
        .unwrap_or_else(|e| e)
}

fn execute_convert_format_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let format = args["format"].as_str().unwrap_or("mp4");
    crate::export::convert_format(input, &output, format).unwrap_or_else(|e| e)
}

fn execute_compress_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args["quality"].as_str().unwrap_or("medium");
    crate::export::compress_video(input, &output, quality).unwrap_or_else(|e| e)
}

fn execute_export_for_platform_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let platform = args["platform"].as_str().unwrap_or("youtube");
    crate::export::export_for_platform(input, &output, platform).unwrap_or_else(|e| e)
}

fn execute_create_thumbnail_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let timestamp = args["timestamp"].as_f64().unwrap_or(0.0);
    // Note: create_thumbnail only takes 3 params (input, output, timestamp) - width/height not supported
    crate::transform::create_thumbnail(input, &output, timestamp).unwrap_or_else(|e| e)
}

fn execute_extract_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_dir = args["output_dir"].as_str().unwrap_or("");
    let frame_rate = args
        .get("frame_rate")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let format = args.get("format").and_then(|v| v.as_str()).unwrap_or("png");
    crate::export::extract_frames(input, output_dir, frame_rate, format).unwrap_or_else(|e| e)
}

fn execute_picture_in_picture_claude(args: &Value) -> String {
    let main_video = args["main_video"].as_str().unwrap_or("");
    let pip_video = args["pip_video"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x = args["x"].as_u64().unwrap_or(0).to_string();
    let y = args["y"].as_u64().unwrap_or(0).to_string();
    // Note: scale parameter is not supported by picture_in_picture function
    crate::advanced::picture_in_picture(main_video, pip_video, &output, &x, &y)
        .unwrap_or_else(|e| e)
}

fn execute_chroma_key_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let background = args["background_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let key_color = args
        .get("key_color")
        .and_then(|v| v.as_str())
        .unwrap_or("green");
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.3) as f32;
    let blend = 0.1f32; // Default blend value for smooth edges
    crate::advanced::chroma_key(input, background, &output, key_color, similarity, blend)
        .unwrap_or_else(|e| e)
}

fn execute_split_screen_claude(args: &Value) -> String {
    let video1 = args["video1"].as_str().unwrap_or("");
    let video2 = args["video2"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let orientation = args["orientation"].as_str().unwrap_or("horizontal");
    crate::advanced::split_screen(video1, video2, &output, orientation).unwrap_or_else(|e| e)
}

fn execute_stabilize_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args["strength"].as_u64().unwrap_or(5) as u32;
    crate::transform::stabilize_video(input, &output, strength).unwrap_or_else(|e| e)
}

/// Polyfork 3D asset catalog search (owner approval Nov 13 2026).
/// Public JSON API, no key needed for free assets. Returns compact rows the
/// agent can place directly into a HyperFrames composition (three.js GLB or
/// createAsset() ES module, both CORS-open hotlinks).
async fn execute_polyfork_search(args: &Value) -> String {
    let query = args["query"].as_str().unwrap_or("").trim();
    let class = args["asset_class"].as_str().unwrap_or("").trim();
    let max_tri = args["max_triangles"].as_u64();
    let per_page = args["per_page"].as_u64().unwrap_or(8).clamp(1, 20);

    if query.is_empty() {
        return "❌ Error: query is required for Polyfork search".to_string();
    }

    let mut url = format!(
        "https://polyfork.dev/api/assets?q={}&per_page={}",
        urlencode(query),
        per_page
    );
    if !class.is_empty() {
        url.push_str(&format!("&class={}", urlencode(class)));
    }
    if let Some(t) = max_tri {
        url.push_str(&format!("&max_triangles={}", t));
    }

    let resp =
        match tokio::time::timeout(std::time::Duration::from_secs(30), reqwest::get(&url)).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return format!("❌ Polyfork request failed: {}", e),
            Err(_) => return "❌ Polyfork request timed out (30s)".to_string(),
        };
    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return format!("❌ Polyfork returned invalid JSON: {}", e),
    };

    let assets = body
        .get("assets")
        .or_else(|| body.get("results"))
        .or_else(|| body.get("items"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if assets.is_empty() {
        let coverage = body
            .get("coverage")
            .and_then(|c| c.as_str())
            .unwrap_or("none");
        let unmatched = body
            .get("unmatched_terms")
            .and_then(|u| u.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let mut out = format!(
            "⚠️ No Polyfork assets matched (coverage: {coverage}). Relax filters or reword the query."
        );
        if !unmatched.is_empty() {
            out.push_str(&format!(" No matches for: {unmatched}."));
        }
        return out;
    }

    let mut out = String::from("🧊 Polyfork 3D assets (free, commercial, no attribution):\n");
    out.push_str("Embed in HyperFrames: import the .mjs module (import createAsset from '<mjs_url>'; scene.add(createAsset(params))) OR the GLB via three.js GLTFLoader — both hotlink directly, CORS-open. Use the import map entries 'three' and 'three/addons/' (trailing slash required). Wait for the model to load BEFORE the timeline starts (seek-safe). Characters carry Idle/Walk/Run clips.\n\n");
    for a in assets.iter() {
        let id = a.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let name = a.get("name").and_then(|v| v.as_str()).unwrap_or(id);
        let tris = a.get("triangles").and_then(|v| v.as_u64()).unwrap_or(0);
        let size = a.get("size_m").cloned().unwrap_or(Value::Null);
        let rig = [
            ("has_rig", a.get("has_rig")),
            ("has_skeleton", a.get("has_skeleton")),
            ("has_ik", a.get("has_ik")),
        ]
        .iter()
        .filter(|(_, v)| v.map(|x| x.as_bool().unwrap_or(false)).unwrap_or(false))
        .map(|(k, _)| *k)
        .collect::<Vec<_>>()
        .join(",");
        out.push_str(&format!(
            "- id={id} | {name} | tris={tris} | size_m={size}{}\n  glb: https://polyfork.dev/cdn/{id}.glb | module: https://polyfork.dev/cdn/{id}.mjs | knobs: https://polyfork.dev/cdn/{id}-params.json\n",
            if rig.is_empty() { String::new() } else { format!(" | {rig}") }
        ));
    }
    let total = body.get("total").and_then(|v| v.as_u64());
    if let Some(t) = total {
        out.push_str(&format!("\n(total matches: {t})"));
    }
    out
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

async fn execute_pexels_search_claude(args: &Value) -> String {
    let query = args["query"].as_str().unwrap_or("");
    let media_type = args["media_type"].as_str().unwrap_or("videos");
    let per_page = args.get("per_page").and_then(|v| v.as_u64()).unwrap_or(15) as i32;

    if query.is_empty() {
        return "❌ Error: query is required for Pexels search".to_string();
    }

    // Get Pexels API key from environment
    let api_key = match std::env::var("PEXELS_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => return "❌ Error: PEXELS_API_KEY environment variable not set".to_string(),
    };

    let pexels_client = crate::pexels_client::PexelsClient::new(api_key);

    match media_type {
        "videos" => {
            match pexels_client
                .search_videos(query, Some(per_page), None, None, None, None, None)
                .await
            {
                Ok(response) => serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|_| format!("❌ Failed to serialize Pexels response")),
                Err(e) => format!("❌ Pexels search failed: {}", e),
            }
        }
        "photos" => {
            match pexels_client
                .search_photos(query, Some(per_page), None, None, None, None)
                .await
            {
                Ok(response) => serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|_| format!("❌ Failed to serialize Pexels response")),
                Err(e) => format!("❌ Pexels search failed: {}", e),
            }
        }
        _ => format!(
            "❌ Invalid media_type: {}. Use 'videos' or 'photos'",
            media_type
        ),
    }
}

async fn execute_sketchfab_search_claude(args: &Value) -> String {
    let query = args["query"].as_str().unwrap_or("");
    let categories = args.get("categories").and_then(|v| v.as_str());
    let animated = args.get("animated").and_then(|v| v.as_bool());
    let sort_by = args.get("sort_by").and_then(|v| v.as_str());

    if query.is_empty() {
        return "❌ Error: query is required for Sketchfab search".to_string();
    }

    let client = match crate::sketchfab_client::SketchfabClient::from_env() {
        Ok(c) => c,
        Err(e) => return format!("❌ Sketchfab search failed: {}", e),
    };

    match client
        .search(query, categories, sort_by, None, animated, None, None, None)
        .await
    {
        Ok(response) => crate::sketchfab_client::SketchfabClient::format_search_results(&response),
        Err(e) => format!("❌ Sketchfab search failed: {}", e),
    }
}

/// Download a file from a URL to a local path. Used by sketchfab_download.
async fn download_file_to_path(url: &str, path: &str) -> Result<(), String> {
    let resp = reqwest::get(url)
        .await
        .map_err(|e| format!("download failed: {}", e))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("read response failed: {}", e))?;
    tokio::fs::write(path, &bytes)
        .await
        .map_err(|e| format!("write file failed: {}", e))?;
    Ok(())
}

/// Upload a file to object storage (R2 primary, S3 fallback) using a router
/// built from the environment (no AppState dependency).
async fn upload_to_r2_raw(local_path: &str, key: &str) -> Result<String, String> {
    let router = crate::storage::router_from_env().await.ok_or_else(|| {
        "R2 not configured (R2_ENDPOINT/R2_ACCESS_KEY_ID/R2_SECRET_ACCESS_KEY/R2_BUCKET)"
            .to_string()
    })?;
    router.upload_file(local_path, key).await
}

async fn execute_sketchfab_get_model_claude(args: &Value) -> String {
    let uid = args["uid"].as_str().unwrap_or("");

    if uid.is_empty() {
        return "❌ Error: uid is required for sketchfab_get_model".to_string();
    }

    let client = match crate::sketchfab_client::SketchfabClient::from_env() {
        Ok(c) => c,
        Err(e) => return format!("❌ Sketchfab get model failed: {}", e),
    };

    match client.get_model(uid).await {
        Ok(detail) => serde_json::to_string_pretty(&detail)
            .unwrap_or_else(|_| "❌ Failed to serialize model detail".to_string()),
        Err(e) => format!("❌ Sketchfab get model failed: {}", e),
    }
}

async fn execute_sketchfab_download_claude(args: &Value) -> String {
    let uid = args["uid"].as_str().unwrap_or("");
    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("gltf");
    if uid.is_empty() {
        return "❌ Error: uid is required for sketchfab_download".to_string();
    }

    let client = match crate::sketchfab_client::SketchfabClient::from_env() {
        Ok(c) => c,
        Err(e) => return format!("❌ Sketchfab download failed: {}", e),
    };

    match client.request_download_url(uid).await {
        Ok(download_resp) => {
            let archive = match format {
                "usdz" => download_resp.usdz.as_ref(),
                "source" => download_resp.source.as_ref(),
                _ => download_resp.gltf.as_ref(),
            };
            let archive = match archive {
                Some(a) => a,
                None => {
                    // Fallback: try gltf if requested format not available
                    match download_resp.gltf.as_ref() {
                        Some(g) => g,
                        None => {
                            return format!(
                                "❌ No downloadable archive available for model '{}'",
                                uid
                            )
                        }
                    }
                }
            };

            let url = &archive.url;
            let ext = if format == "usdz" { "usdz" } else { "zip" };

            // Download to temp
            let temp_dir = std::env::temp_dir();
            let temp_path =
                temp_dir.join(format!("sketchfab_{}_{}.{}", uid, std::process::id(), ext));
            let temp_str = temp_path.to_string_lossy().to_string();

            match tokio::fs::write(&temp_path, Vec::new()).await {
                Ok(_) => {}
                Err(e) => return format!("❌ Failed creating temp file: {}", e),
            }

            match download_file_to_path(url, &temp_str).await {
                Ok(()) => {
                    let r2_key = format!("models/sketchfab/{}.{}", uid, ext);
                    match upload_to_r2_raw(&temp_str, &r2_key).await {
                        Ok(r2_url) => {
                            let _ = tokio::fs::remove_file(&temp_path).await;
                            format!(
                                "✅ Downloaded Sketchfab model '{}' ({}): {}\nStored in R2 for use in Blender scenes.",
                                uid, format, r2_url
                            )
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&temp_path).await;
                            format!("❌ Sketchfab download failed to upload to R2: {}", e)
                        }
                    }
                }
                Err(e) => format!("❌ Sketchfab download failed: {}", e),
            }
        }
        Err(crate::sketchfab_client::SketchfabError::Api { status: 403, body }) => {
            format!(
                "❌ Download requires OAuth2 authentication for this model.\n\
                 The API Token works for search and model info, but this model requires the user\n\
                 to be logged in with a Sketchfab account (OAuth2).\n\
                 Model UID: {}\nError: {}",
                uid, body
            )
        }
        Err(e) => format!("❌ Sketchfab download failed: {}", e),
    }
}

async fn execute_pexels_download_video_claude(args: &Value) -> String {
    let video_url = args["video_url"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");

    if video_url.is_empty() || output_file.is_empty() {
        return "❌ Error: video_url and output_file are required".to_string();
    }

    tracing::info!(
        "📥 pexels_download_video: Starting download from {} to {}",
        video_url,
        output_file
    );
    match download_file_from_url(video_url, output_file).await {
        Ok(_) => {
            tracing::info!(
                "✅ pexels_download_video: Download successful - {}",
                output_file
            );
            format!(
                "✅ Successfully downloaded video from Pexels to: {}",
                output_file
            )
        }
        Err(e) => {
            tracing::error!("❌ pexels_download_video: Download failed - {}", e);
            format!("❌ Failed to download video: {}", e)
        }
    }
}

async fn execute_pexels_download_photo_claude(args: &Value) -> String {
    let photo_url = args["photo_url"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");

    if photo_url.is_empty() || output_file.is_empty() {
        return "❌ Error: photo_url and output_file are required".to_string();
    }

    tracing::info!(
        "📥 pexels_download_photo: Starting download from {} to {}",
        photo_url,
        output_file
    );
    match download_file_from_url(photo_url, output_file).await {
        Ok(_) => {
            tracing::info!(
                "✅ pexels_download_photo: Download successful - {}",
                output_file
            );
            format!(
                "✅ Successfully downloaded photo from Pexels to: {}",
                output_file
            )
        }
        Err(e) => {
            tracing::error!("❌ pexels_download_photo: Download failed - {}", e);
            format!("❌ Failed to download photo: {}", e)
        }
    }
}

async fn execute_pexels_get_trending_claude(args: &Value) -> String {
    let per_page = args.get("per_page").and_then(|v| v.as_u64()).unwrap_or(15) as i32;

    // Get Pexels API key from environment
    let api_key = match std::env::var("PEXELS_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => return "❌ Error: PEXELS_API_KEY environment variable not set".to_string(),
    };

    let pexels_client = crate::pexels_client::PexelsClient::new(api_key);

    match pexels_client
        .get_trending_videos(Some(per_page), None)
        .await
    {
        Ok(response) => serde_json::to_string_pretty(&response)
            .unwrap_or_else(|_| format!("❌ Failed to serialize trending videos response")),
        Err(e) => format!("❌ Failed to get trending videos: {}", e),
    }
}

async fn execute_pexels_get_curated_claude(args: &Value) -> String {
    let per_page = args.get("per_page").and_then(|v| v.as_u64()).unwrap_or(15) as i32;

    // Get Pexels API key from environment
    let api_key = match std::env::var("PEXELS_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => return "❌ Error: PEXELS_API_KEY environment variable not set".to_string(),
    };

    let pexels_client = crate::pexels_client::PexelsClient::new(api_key);

    match pexels_client.get_curated_photos(Some(per_page), None).await {
        Ok(response) => serde_json::to_string_pretty(&response)
            .unwrap_or_else(|_| format!("❌ Failed to serialize curated photos response")),
        Err(e) => format!("❌ Failed to get curated photos: {}", e),
    }
}

async fn execute_analyze_image_claude(args: &Value) -> String {
    let image_path = args["image_path"].as_str().unwrap_or("");
    let analysis_type = args
        .get("analysis_type")
        .and_then(|v| v.as_str())
        .unwrap_or("general");

    if image_path.is_empty() {
        return "❌ Error: image_path is required".to_string();
    }

    // Check if file exists
    if tokio::fs::metadata(image_path).await.is_err() {
        return format!("❌ Error: Image file not found: {}", image_path);
    }

    // Get Gemini API key from environment
    let api_key = match std::env::var("VIDEO_GEMINI_API_KEY")
        .or_else(|_| std::env::var("GEMINI_API_KEY"))
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    {
        Ok(key) if !key.is_empty() => key,
        _ => {
            return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
                .to_string()
        }
    };

    let gemini_client = crate::gemini_client::GeminiClient::new(api_key);

    // Create analysis prompt based on type
    let prompt = match analysis_type {
        "detailed" => "Provide a detailed analysis of this image, including: composition, lighting, colors, subjects, objects, mood, style, and any text or graphics present.",
        "objects" => "List and describe all objects visible in this image with their positions and characteristics.",
        "colors" => "Analyze the color palette of this image, identifying dominant colors, color harmony, and mood created by the colors.",
        _ => "Describe what you see in this image in detail.",
    };

    // NIM-first (de-gemini-fication, Nov 18 2026): use the NIM vision model
    // when configured; Gemini stays as the fallback.
    if let Some(nim_key) = std::env::var("NVIDIA_API_KEY")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
    {
        let nim = crate::nvidia_nim_client::NvidiaNimClient::new_vision(nim_key);
        let bytes = std::fs::read(image_path).unwrap_or_default();
        if !bytes.is_empty() {
            match nim.analyze_images_bytes(&[bytes], &prompt).await {
                Ok(analysis) => {
                    return format!(
                        "🖼️ **Image Analysis: {}**\n\nType: {}\n\n{}",
                        image_path, analysis_type, analysis
                    );
                }
                Err(e) => {
                    tracing::warn!("NIM image analysis failed, falling back to Gemini: {}", e);
                }
            }
        }
    }

    match gemini_client
        .analyze_video_content(image_path, Some(prompt.to_string()))
        .await
    {
        Ok(analysis) => {
            format!(
                "🖼️ **Image Analysis: {}**\n\nType: {}\n\n{}",
                image_path, analysis_type, analysis
            )
        }
        Err(e) => format!("❌ Failed to analyze image: {}", e),
    }
}

async fn execute_generate_text_to_speech_claude(args: &Value) -> String {
    let text = args["text"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");
    let voice = args
        .get("voice")
        .and_then(|v| v.as_str())
        .unwrap_or("neutral");
    let _speed = args.get("speed").and_then(|v| v.as_f64()).unwrap_or(1.0);

    if text.is_empty() || output_file.is_empty() {
        return "❌ Error: text and output_file are required".to_string();
    }

    // Get Gemini API key
    let api_key = match std::env::var("VIDEO_GEMINI_API_KEY")
        .or_else(|_| std::env::var("GEMINI_API_KEY"))
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    {
        Ok(key) if !key.is_empty() => key,
        _ => {
            return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
                .to_string()
        }
    };

    // Map voice preference to Gemini voice names
    let voice_name = match voice.to_lowercase().as_str() {
        "male" => "Kore",
        "female" => "Aoede",
        "neutral" => "Puck",
        _ => "Puck",
    };

    // Build TTS request for Gemini 2.5 Flash TTS
    let request = serde_json::json!({
        "contents": [{
            "parts": [{
                "text": text
            }],
            "role": "user"
        }],
        "generationConfig": {
            "response_modalities": ["AUDIO"],
            "speech_config": {
                "voice_config": {
                    "prebuilt_voice_config": {
                        "voice_name": voice_name
                    }
                }
            }
        }
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300)) // hard cap: hung calls previously wedged pipeline workers
        .build()
        .unwrap_or_default();
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-preview-tts:generateContent?key={}", api_key);

    match client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&request)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            match response.text().await {
                Ok(response_text) => {
                    // Parse response to extract audio data
                    if let Ok(json_response) =
                        serde_json::from_str::<serde_json::Value>(&response_text)
                    {
                        if let Some(candidates) = json_response["candidates"].as_array() {
                            if let Some(candidate) = candidates.first() {
                                if let Some(content) = candidate.get("content") {
                                    if let Some(parts) = content["parts"].as_array() {
                                        for part in parts {
                                            if let Some(inline_data) = part.get("inlineData") {
                                                if let Some(data) = inline_data["data"].as_str() {
                                                    // Decode base64 audio and save
                                                    match BASE64_STANDARD.decode(data) {
                                                        Ok(audio_bytes) => {
                                                            match tokio::fs::write(&output_file, &audio_bytes).await {
                                                                Ok(_) => return format!("✅ Successfully generated speech audio and saved to: {}", output_file),
                                                                Err(e) => return format!("❌ Failed to save audio file: {}", e),
                                                            }
                                                        }
                                                        Err(e) => {
                                                            return format!(
                                                            "❌ Failed to decode audio data: {}",
                                                            e
                                                        )
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    format!("❌ No audio data found in TTS response")
                }
                Err(e) => format!("❌ Failed to read TTS response: {}", e),
            }
        }
        Ok(response) => {
            let status = response.status();
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            format!("❌ TTS API error ({}): {}", status, error_text)
        }
        Err(e) => format!("❌ Failed to call TTS API: {}", e),
    }
}

/// Build a provider-agnostic prompt for video-script generation.
///
/// Used by the provider-chain fallback in the `generate_video_script` handlers.
/// The Gemini path builds its own script-tuned prompts; this one is deliberately
/// generic so it works with any instruction-following text model (Qwen, NVIDIA
/// NIM, DeepSeek).
fn build_video_script_prompt(topic: &str, style: &str, duration: f64, tone: &str) -> String {
    let approx_words = (duration * 2.5) as u32;
    format!(
        "Create a {duration:.0}-second {style} video script about \"{topic}\".\n\n\
         Target audience / tone: {tone}.\n\
         Approximate narration length: {approx_words} words (~150 words per minute).\n\n\
         Requirements:\n\
         - Strong opening hook\n\
         - Clear, well-structured narration segments (optionally with timestamps)\n\
         - Accurate, specific information about the topic\n\
         - Natural spoken phrasing suitable for text-to-speech\n\
         - A concise summary or call to action at the end\n\n\
         Return only the script text (no markdown fences, no preamble)."
    )
}

/// Format the tool response for a generated video script.
fn format_video_script_result(
    topic: &str,
    duration: f64,
    style: &str,
    tone: &str,
    script: &str,
) -> String {
    format!(
        "📝 **Video Script Generated**\n\nTopic: {}\nDuration: {:.0}s\nStyle: {}\nTone: {}\n\n{}",
        topic, duration, style, tone, script
    )
}

async fn execute_generate_video_script_claude(args: &Value) -> String {
    let topic = args["topic"].as_str().unwrap_or("");
    let duration = args["duration"].as_f64().unwrap_or(60.0);
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("educational");
    let tone = args
        .get("tone")
        .and_then(|v| v.as_str())
        .unwrap_or("professional");

    if topic.is_empty() {
        return "❌ Error: topic is required".to_string();
    }

    // Preferred: provider chain (Qwen → NVIDIA NIM → DeepSeek). This avoids the
    // ~1h Gemini quota stall when Gemini is rate-limited.
    let prompt = build_video_script_prompt(topic, style, duration, tone);
    match crate::llm_utils::generate_video_script_best_effort(&prompt).await {
        Ok(script) => {
            let trimmed = script.trim();
            if trimmed.chars().count() < 80 {
                return format!(
                    "❌ generate_video_script failed: provider returned an empty/truncated script ({} chars). Retry with a scene-by-scene script of at least 80 characters.",
                    trimmed.chars().count()
                );
            }
            tracing::info!("✅ Video script generated via provider chain (Claude path)");
            return format_video_script_result(topic, duration, style, tone, trimmed);
        }
        Err(e) => {
            tracing::warn!(
                "⚠️ Provider chain failed for video script ({}), falling back to Gemini",
                e
            );
        }
    }

    // Last resort: the Gemini script-tuned path.
    let api_key = match std::env::var("VIDEO_GEMINI_API_KEY")
        .or_else(|_| std::env::var("GEMINI_API_KEY"))
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    {
        Ok(key) if !key.is_empty() => key,
        _ => {
            return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
                .to_string()
        }
    };

    let gemini_client = crate::gemini_client::GeminiClient::new(api_key);

    match gemini_client
        .generate_video_script(
            style,
            topic,
            &format!("Create a {} video about {}", style, topic),
            duration as u32,
            Some(tone),
            Some(style),
        )
        .await
    {
        Ok(script) => {
            let trimmed = script.trim();
            if trimmed.chars().count() < 80 {
                format!(
                    "❌ generate_video_script failed: provider returned an empty/truncated script ({} chars). Retry with a scene-by-scene script of at least 80 characters.",
                    trimmed.chars().count()
                )
            } else {
                format_video_script_result(topic, duration, style, tone, trimmed)
            }
        }
        Err(e) => format!("❌ Failed to generate video script: {}", e),
    }
}

fn execute_create_blank_video_claude(args: &Value) -> String {
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let duration = args["duration"].as_f64().unwrap_or(10.0);
    let width = args["width"].as_u64().unwrap_or(1920) as u32;
    let height = args["height"].as_u64().unwrap_or(1080) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::utils::create_blank_video(&output, duration, width, height, color).unwrap_or_else(|e| e)
}

fn execute_submit_final_answer_claude(args: &Value) -> String {
    let summary = args["summary"].as_str().unwrap_or("Task completed");
    let output_files = args
        .get("output_files")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();

    // Reject audio-only submissions — the agent must produce a video (.mp4).
    for f in &output_files {
        let lower = f.to_lowercase();
        if lower.ends_with(".mp3")
            || lower.ends_with(".wav")
            || lower.ends_with(".aac")
            || lower.ends_with(".ogg")
            || lower.ends_with(".flac")
        {
            return format!(
                "submit_final_answer REJECTED: '{}' is an audio file, not a video.                  This task requires a video deliverable (.mp4). Do NOT call submit_final_answer                  with audio files. Go back and call hyperframes_render to build the video,                  then add_audio, then review_video, then submit_final_answer with the .mp4.",
                f
            );
        }
    }

    let mut response = format!("✅ {}\n\n", summary);

    if !output_files.is_empty() {
        tracing::info!(
            output_count = output_files.len(),
            summary = %summary,
            "submit_final_answer emitted output artifacts (Claude)"
        );
        response.push_str("📥 **Your edited videos are ready!**\n\n");
        for file_path in output_files {
            // Generate deterministic file ID from path (same as download endpoint uses)
            let file_id = generate_file_id_from_path(file_path);
            let file_name = std::path::Path::new(file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video.mp4");

            // Create download, stream, and YouTube upload URLs (frontend will convert to buttons)
            response.push_str(&format!("**{}**\n", file_name));
            response.push_str(&format!(
                "Artifact: `generated-artifact://output/{}`\n",
                file_id
            ));
            response.push_str(&format!("Download: `/api/outputs/download/{}`\n", file_id));
            response.push_str(&format!("Stream: `/api/outputs/stream/{}`\n", file_id));
            response.push_str(&format!("YouTube: `{}|{}`\n\n", file_path, file_name));
        }
    } else {
        tracing::warn!(
            summary = %summary,
            "submit_final_answer returned without output artifacts (Claude)"
        );
    }

    response
}

/// Generate deterministic file ID from path (matches output.rs logic)
fn generate_file_id_from_path(path: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

// ============================================================================
// GEMINI TOOL EXECUTORS (args: &HashMap<String, Value>)
// ============================================================================

fn execute_trim_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let start = args
        .get("start_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let end = args
        .get("end_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::core::trim_video(input, &output, start, end).unwrap_or_else(|e| e)
}

fn execute_merge_videos_gemini(args: &HashMap<String, Value>) -> String {
    let input_files: Vec<String> = args
        .get("input_files")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::core::merge_videos(&input_files, &output).unwrap_or_else(|e| e)
}

fn execute_analyze_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match crate::core::analyze_video(input) {
        Ok(metadata) => serde_json::to_string_pretty(&metadata)
            .unwrap_or_else(|_| "Failed to serialize metadata".to_string()),
        Err(e) => e,
    }
}

fn execute_split_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_prefix = args
        .get("output_prefix")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let segment_duration = args
        .get("segment_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    crate::core::split_video(input, output_prefix, segment_duration).unwrap_or_else(|e| e)
}

fn execute_add_text_overlay_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let x = &args
        .get("x")
        .and_then(|v| v.as_u64())
        .unwrap_or(960)
        .to_string();
    let y = &args
        .get("y")
        .and_then(|v| v.as_u64())
        .unwrap_or(540)
        .to_string();
    let font_file = args
        .get("font_file")
        .and_then(|v| v.as_str())
        .unwrap_or("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf");
    let font_size = args.get("font_size").and_then(|v| v.as_u64()).unwrap_or(48) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white");
    let start_time = args
        .get("start_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let end_time = args
        .get("end_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(999999.0);
    crate::visual::add_text_overlay(
        input, &output, text, x, y, font_file, font_size, color, start_time, end_time,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_filter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let filter = args
        .get("filter_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::apply_filter(input, &output, filter, intensity).unwrap_or_else(|e| e)
}

fn execute_add_overlay_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let overlay = args
        .get("overlay_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::add_overlay(input, overlay, &output, x, y).unwrap_or_else(|e| e)
}

fn execute_adjust_color_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let brightness = args
        .get("brightness")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let contrast = args.get("contrast").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    // Note: hue is not supported by adjust_color function (only brightness, contrast, saturation)
    crate::visual::adjust_color(input, &output, brightness, contrast, saturation)
        .unwrap_or_else(|e| e)
}

fn execute_add_subtitles_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let subtitle_text = args
        .get("subtitle_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // Note: add_subtitles only takes (input, subtitle, output) - font_size and color not supported
    crate::visual::add_subtitles(input, subtitle_text, output).unwrap_or_else(|e| e)
}

fn execute_resize_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    crate::transform::resize_video(input, &output, width, height).unwrap_or_else(|e| e)
}

fn execute_crop_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    crate::transform::crop_video(input, &output, width, height, x, y).unwrap_or_else(|e| e)
}

fn execute_rotate_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let degrees = args.get("degrees").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let angle_str = format!("{}", degrees as i32);
    crate::transform::rotate_video(input, &output, &angle_str).unwrap_or_else(|e| e)
}

fn execute_adjust_speed_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let speed_factor = args
        .get("speed_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::transform::adjust_speed(input, &output, speed_factor).unwrap_or_else(|e| e)
}

fn execute_flip_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let direction = args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("horizontal");
    crate::transform::flip_video(input, &output, direction).unwrap_or_else(|e| e)
}

fn execute_scale_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let scale_factor = args
        .get("scale_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let algorithm = "bicubic"; // Default scaling algorithm
    crate::transform::scale_video(input, &output, scale_factor, algorithm).unwrap_or_else(|e| e)
}

fn execute_extract_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let format = args.get("format").and_then(|v| v.as_str()).unwrap_or("mp3");
    crate::audio::extract_audio(input, &output, format).unwrap_or_else(|e| e)
}

fn execute_add_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = resolve_local_path(
        args.get("input_file")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let audio_file = resolve_local_path(
        args.get("audio_file")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    // Note: add_audio signature is (video, audio, output) - no replace parameter
    crate::audio::add_audio(&input, &audio_file, &output)
        .unwrap_or_else(|e| format!("add_audio failed: {}", e))
}

fn execute_adjust_volume_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let volume_factor = args
        .get("volume_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::adjust_volume(input, &output, volume_factor).unwrap_or_else(|e| e)
}

fn execute_fade_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let fade_in_duration = args
        .get("fade_in_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let fade_out_duration = args
        .get("fade_out_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    // fade_audio requires total duration as 5th parameter - use analyze_video to get it or estimate
    let duration = 60.0; // Default estimate - ideally should analyze video first
    crate::audio::fade_audio(
        input,
        &output,
        fade_in_duration,
        fade_out_duration,
        duration,
    )
    .unwrap_or_else(|e| e)
}

fn execute_add_transition_gemini(args: &HashMap<String, Value>) -> String {
    let input1 = args
        .get("input_file1")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input2 = args
        .get("input_file2")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let transition_type = args
        .get("transition_type")
        .and_then(|v| v.as_str())
        .unwrap_or("fade");
    let duration = args
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let offset = args
        .get("offset_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::add_transition(input1, input2, &output, transition_type, duration, offset)
        .unwrap_or_else(|e| e)
}

fn execute_add_animated_text_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let animation_type = args
        .get("animation_type")
        .and_then(|v| v.as_str())
        .unwrap_or("fade_in");
    let start_time = args
        .get("start_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(3.0);
    crate::visual::add_animated_text(input, &output, text, animation_type, start_time, duration)
        .unwrap_or_else(|e| e)
}

fn execute_apply_filter_chain_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let filters: Vec<(String, serde_json::Value)> = args
        .get("filters")
        .and_then(|v| v.as_array())
        .unwrap_or(&vec![])
        .iter()
        .filter_map(|f| {
            let name = f["name"].as_str()?.to_string();
            let value = f["value"].clone();
            Some((name, value))
        })
        .collect();
    crate::visual::apply_filter_chain(input, &output, &filters).unwrap_or_else(|e| e)
}

fn execute_apply_audio_effect_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let effect = args
        .get("effect")
        .and_then(|v| v.as_str())
        .unwrap_or("echo");
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    crate::audio::apply_audio_effect(input, &output, effect, intensity).unwrap_or_else(|e| e)
}

fn execute_deinterlace_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("0");
    crate::transform::deinterlace_video(input, &output, mode).unwrap_or_else(|e| e)
}

fn execute_export_custom_quality_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args
        .get("quality")
        .and_then(|v| v.as_str())
        .unwrap_or("medium");
    let resolution = match (
        args.get("width").and_then(|v| v.as_u64()),
        args.get("height").and_then(|v| v.as_u64()),
    ) {
        (Some(w), Some(h)) => Some((w as u32, h as u32)),
        _ => None,
    };
    let bitrate = args
        .get("bitrate_kbps")
        .and_then(|v| v.as_u64())
        .map(|b| b as u32);
    crate::export::export_custom_quality(input, &output, quality, resolution, bitrate)
        .unwrap_or_else(|e| e)
}

fn execute_convert_format_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let format = args.get("format").and_then(|v| v.as_str()).unwrap_or("mp4");
    crate::export::convert_format(input, &output, format).unwrap_or_else(|e| e)
}

fn execute_compress_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let quality = args
        .get("quality")
        .and_then(|v| v.as_str())
        .unwrap_or("medium");
    crate::export::compress_video(input, &output, quality).unwrap_or_else(|e| e)
}

fn execute_export_for_platform_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let platform = args
        .get("platform")
        .and_then(|v| v.as_str())
        .unwrap_or("youtube");
    crate::export::export_for_platform(input, &output, platform).unwrap_or_else(|e| e)
}

fn execute_create_thumbnail_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let timestamp = args
        .get("timestamp")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    // Note: create_thumbnail only takes 3 params (input, output, timestamp) - width/height not supported
    crate::transform::create_thumbnail(input, &output, timestamp).unwrap_or_else(|e| e)
}

fn execute_extract_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_dir = args
        .get("output_dir")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let frame_rate = args
        .get("frame_rate")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let format = args.get("format").and_then(|v| v.as_str()).unwrap_or("png");
    crate::export::extract_frames(input, output_dir, frame_rate, format).unwrap_or_else(|e| e)
}

fn execute_picture_in_picture_gemini(args: &HashMap<String, Value>) -> String {
    let main_video = args
        .get("main_video")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let pip_video = args.get("pip_video").and_then(|v| v.as_str()).unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let x = args
        .get("x")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .to_string();
    let y = args
        .get("y")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .to_string();
    // Note: scale parameter is not supported by picture_in_picture function
    crate::advanced::picture_in_picture(main_video, pip_video, &output, &x, &y)
        .unwrap_or_else(|e| e)
}

fn execute_chroma_key_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let background = args
        .get("background_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let key_color = args
        .get("key_color")
        .and_then(|v| v.as_str())
        .unwrap_or("green");
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.3) as f32;
    let blend = 0.1f32; // Default blend value for smooth edges
    crate::advanced::chroma_key(input, background, &output, key_color, similarity, blend)
        .unwrap_or_else(|e| e)
}

fn execute_split_screen_gemini(args: &HashMap<String, Value>) -> String {
    let video1 = args.get("video1").and_then(|v| v.as_str()).unwrap_or("");
    let video2 = args.get("video2").and_then(|v| v.as_str()).unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let orientation = args
        .get("orientation")
        .and_then(|v| v.as_str())
        .unwrap_or("horizontal");
    crate::advanced::split_screen(video1, video2, &output, orientation).unwrap_or_else(|e| e)
}

fn execute_stabilize_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let strength = args.get("strength").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    crate::transform::stabilize_video(input, &output, strength).unwrap_or_else(|e| e)
}

async fn execute_pexels_search_gemini(args: &HashMap<String, Value>) -> String {
    let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let media_type = args
        .get("media_type")
        .and_then(|v| v.as_str())
        .unwrap_or("videos");
    let per_page = args.get("per_page").and_then(|v| v.as_u64()).unwrap_or(15) as i32;

    if query.is_empty() {
        return "❌ Error: query is required for Pexels search".to_string();
    }

    // Get Pexels API key from environment
    let api_key = match std::env::var("PEXELS_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => return "❌ Error: PEXELS_API_KEY environment variable not set".to_string(),
    };

    let pexels_client = crate::pexels_client::PexelsClient::new(api_key);

    match media_type {
        "videos" => {
            match pexels_client
                .search_videos(query, Some(per_page), None, None, None, None, None)
                .await
            {
                Ok(response) => serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|_| format!("❌ Failed to serialize Pexels response")),
                Err(e) => format!("❌ Pexels search failed: {}", e),
            }
        }
        "photos" => {
            match pexels_client
                .search_photos(query, Some(per_page), None, None, None, None)
                .await
            {
                Ok(response) => serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|_| format!("❌ Failed to serialize Pexels response")),
                Err(e) => format!("❌ Pexels search failed: {}", e),
            }
        }
        _ => format!(
            "❌ Invalid media_type: {}. Use 'videos' or 'photos'",
            media_type
        ),
    }
}

async fn execute_sketchfab_search_gemini(args: &HashMap<String, Value>) -> String {
    let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let categories = args.get("categories").and_then(|v| v.as_str());
    let animated = args.get("animated").and_then(|v| v.as_bool());
    let sort_by = args.get("sort_by").and_then(|v| v.as_str());

    if query.is_empty() {
        return "❌ Error: query is required for Sketchfab search".to_string();
    }

    let client = match crate::sketchfab_client::SketchfabClient::from_env() {
        Ok(c) => c,
        Err(e) => return format!("❌ Sketchfab search failed: {}", e),
    };

    match client
        .search(query, categories, sort_by, None, animated, None, None, None)
        .await
    {
        Ok(response) => crate::sketchfab_client::SketchfabClient::format_search_results(&response),
        Err(e) => format!("❌ Sketchfab search failed: {}", e),
    }
}

async fn execute_sketchfab_get_model_gemini(args: &HashMap<String, Value>) -> String {
    let uid = args.get("uid").and_then(|v| v.as_str()).unwrap_or("");

    if uid.is_empty() {
        return "❌ Error: uid is required for sketchfab_get_model".to_string();
    }

    let client = match crate::sketchfab_client::SketchfabClient::from_env() {
        Ok(c) => c,
        Err(e) => return format!("❌ Sketchfab get model failed: {}", e),
    };

    match client.get_model(uid).await {
        Ok(detail) => serde_json::to_string_pretty(&detail)
            .unwrap_or_else(|_| "❌ Failed to serialize model detail".to_string()),
        Err(e) => format!("❌ Sketchfab get model failed: {}", e),
    }
}

async fn execute_sketchfab_download_gemini(args: &HashMap<String, Value>) -> String {
    let uid = args.get("uid").and_then(|v| v.as_str()).unwrap_or("");
    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("gltf");
    if uid.is_empty() {
        return "❌ Error: uid is required for sketchfab_download".to_string();
    }

    let client = match crate::sketchfab_client::SketchfabClient::from_env() {
        Ok(c) => c,
        Err(e) => return format!("❌ Sketchfab download failed: {}", e),
    };

    match client.request_download_url(uid).await {
        Ok(download_resp) => {
            let archive = match format {
                "usdz" => download_resp.usdz.as_ref(),
                "source" => download_resp.source.as_ref(),
                _ => download_resp.gltf.as_ref(),
            };
            let archive = match archive {
                Some(a) => a,
                None => match download_resp.gltf.as_ref() {
                    Some(g) => g,
                    None => {
                        return format!("❌ No downloadable archive available for model '{}'", uid)
                    }
                },
            };

            let url = &archive.url;
            let ext = if format == "usdz" { "usdz" } else { "zip" };

            let temp_dir = std::env::temp_dir();
            let temp_path =
                temp_dir.join(format!("sketchfab_{}_{}.{}", uid, std::process::id(), ext));
            let temp_str = temp_path.to_string_lossy().to_string();

            match tokio::fs::write(&temp_path, Vec::new()).await {
                Ok(_) => {}
                Err(e) => return format!("❌ Failed creating temp file: {}", e),
            }

            match download_file_to_path(url, &temp_str).await {
                Ok(()) => {
                    let r2_key = format!("models/sketchfab/{}.{}", uid, ext);
                    match upload_to_r2_raw(&temp_str, &r2_key).await {
                        Ok(r2_url) => {
                            let _ = tokio::fs::remove_file(&temp_path).await;
                            format!(
                                "✅ Downloaded Sketchfab model '{}' ({}): {}\nStored in R2 for use in Blender scenes.",
                                uid, format, r2_url
                            )
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&temp_path).await;
                            format!("❌ Sketchfab download failed to upload to R2: {}", e)
                        }
                    }
                }
                Err(e) => format!("❌ Sketchfab download failed: {}", e),
            }
        }
        Err(crate::sketchfab_client::SketchfabError::Api { status: 403, body }) => {
            format!(
                "❌ Download requires OAuth2 authentication for this model.\n\
                 The API Token works for search and model info, but this model requires the user\n\
                 to be logged in with a Sketchfab account (OAuth2).\n\
                 Model UID: {}\nError: {}",
                uid, body
            )
        }
        Err(e) => format!("❌ Sketchfab download failed: {}", e),
    }
}

async fn execute_pexels_download_video_gemini(args: &HashMap<String, Value>) -> String {
    let video_url = args.get("video_url").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);

    if video_url.is_empty() || output_file.is_empty() {
        return "❌ Error: video_url and output_file are required".to_string();
    }

    match download_file_from_url(video_url, &output_file).await {
        Ok(_) => format!(
            "✅ Successfully downloaded video from Pexels to: {}",
            output_file
        ),
        Err(e) => format!("❌ Failed to download video: {}", e),
    }
}

async fn execute_pexels_download_photo_gemini(args: &HashMap<String, Value>) -> String {
    let photo_url = args.get("photo_url").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);

    if photo_url.is_empty() || output_file.is_empty() {
        return "❌ Error: photo_url and output_file are required".to_string();
    }

    match download_file_from_url(photo_url, &output_file).await {
        Ok(_) => format!(
            "✅ Successfully downloaded photo from Pexels to: {}",
            output_file
        ),
        Err(e) => format!("❌ Failed to download photo: {}", e),
    }
}

async fn execute_pexels_get_trending_gemini(args: &HashMap<String, Value>) -> String {
    let per_page = args.get("per_page").and_then(|v| v.as_u64()).unwrap_or(15) as i32;

    // Get Pexels API key from environment
    let api_key = match std::env::var("PEXELS_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => return "❌ Error: PEXELS_API_KEY environment variable not set".to_string(),
    };

    let pexels_client = crate::pexels_client::PexelsClient::new(api_key);

    match pexels_client
        .get_trending_videos(Some(per_page), None)
        .await
    {
        Ok(response) => serde_json::to_string_pretty(&response)
            .unwrap_or_else(|_| format!("❌ Failed to serialize trending videos response")),
        Err(e) => format!("❌ Failed to get trending videos: {}", e),
    }
}

async fn execute_pexels_get_curated_gemini(args: &HashMap<String, Value>) -> String {
    let per_page = args.get("per_page").and_then(|v| v.as_u64()).unwrap_or(15) as i32;

    // Get Pexels API key from environment
    let api_key = match std::env::var("PEXELS_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => return "❌ Error: PEXELS_API_KEY environment variable not set".to_string(),
    };

    let pexels_client = crate::pexels_client::PexelsClient::new(api_key);

    match pexels_client.get_curated_photos(Some(per_page), None).await {
        Ok(response) => serde_json::to_string_pretty(&response)
            .unwrap_or_else(|_| format!("❌ Failed to serialize curated photos response")),
        Err(e) => format!("❌ Failed to get curated photos: {}", e),
    }
}

async fn execute_analyze_image_gemini(args: &HashMap<String, Value>) -> String {
    let image_path = args
        .get("image_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let analysis_type = args
        .get("analysis_type")
        .and_then(|v| v.as_str())
        .unwrap_or("general");

    if image_path.is_empty() {
        return "❌ Error: image_path is required".to_string();
    }

    // Check if file exists
    if tokio::fs::metadata(image_path).await.is_err() {
        return format!("❌ Error: Image file not found: {}", image_path);
    }

    // Get Gemini API key from environment
    let api_key = match std::env::var("VIDEO_GEMINI_API_KEY")
        .or_else(|_| std::env::var("GEMINI_API_KEY"))
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    {
        Ok(key) if !key.is_empty() => key,
        _ => {
            return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
                .to_string()
        }
    };

    let gemini_client = crate::gemini_client::GeminiClient::new(api_key);

    // Create analysis prompt based on type
    let prompt = match analysis_type {
        "detailed" => "Provide a detailed analysis of this image, including: composition, lighting, colors, subjects, objects, mood, style, and any text or graphics present.",
        "objects" => "List and describe all objects visible in this image with their positions and characteristics.",
        "colors" => "Analyze the color palette of this image, identifying dominant colors, color harmony, and mood created by the colors.",
        _ => "Describe what you see in this image in detail.",
    };

    // NIM-first (de-gemini-fication, Nov 18 2026): use the NIM vision model
    // when configured; Gemini stays as the fallback.
    if let Some(nim_key) = std::env::var("NVIDIA_API_KEY")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
    {
        let nim = crate::nvidia_nim_client::NvidiaNimClient::new_vision(nim_key);
        let bytes = std::fs::read(image_path).unwrap_or_default();
        if !bytes.is_empty() {
            match nim.analyze_images_bytes(&[bytes], &prompt).await {
                Ok(analysis) => {
                    return format!(
                        "🖼️ **Image Analysis: {}**\n\nType: {}\n\n{}",
                        image_path, analysis_type, analysis
                    );
                }
                Err(e) => {
                    tracing::warn!("NIM image analysis failed, falling back to Gemini: {}", e);
                }
            }
        }
    }

    match gemini_client
        .analyze_video_content(image_path, Some(prompt.to_string()))
        .await
    {
        Ok(analysis) => {
            format!(
                "🖼️ **Image Analysis: {}**\n\nType: {}\n\n{}",
                image_path, analysis_type, analysis
            )
        }
        Err(e) => format!("❌ Failed to analyze image: {}", e),
    }
}

async fn execute_generate_text_to_speech_gemini(args: &HashMap<String, Value>) -> String {
    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let voice = args
        .get("voice")
        .and_then(|v| v.as_str())
        .unwrap_or("neutral");
    let _speed = args.get("speed").and_then(|v| v.as_f64()).unwrap_or(1.0);

    if text.is_empty() || output_file.is_empty() {
        return "❌ Error: text and output_file are required".to_string();
    }

    // Get Gemini API key
    let api_key = match std::env::var("VIDEO_GEMINI_API_KEY")
        .or_else(|_| std::env::var("GEMINI_API_KEY"))
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    {
        Ok(key) if !key.is_empty() => key,
        _ => {
            return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
                .to_string()
        }
    };

    // Map voice preference to Gemini voice names
    let voice_name = match voice.to_lowercase().as_str() {
        "male" => "Kore",
        "female" => "Aoede",
        "neutral" => "Puck",
        _ => "Puck",
    };

    // Build TTS request for Gemini 2.5 Flash TTS
    let request = serde_json::json!({
        "contents": [{
            "parts": [{
                "text": text
            }],
            "role": "user"
        }],
        "generationConfig": {
            "response_modalities": ["AUDIO"],
            "speech_config": {
                "voice_config": {
                    "prebuilt_voice_config": {
                        "voice_name": voice_name
                    }
                }
            }
        }
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300)) // hard cap: hung calls previously wedged pipeline workers
        .build()
        .unwrap_or_default();
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-preview-tts:generateContent?key={}", api_key);

    match client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&request)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            match response.text().await {
                Ok(response_text) => {
                    // Parse response to extract audio data
                    if let Ok(json_response) =
                        serde_json::from_str::<serde_json::Value>(&response_text)
                    {
                        if let Some(candidates) = json_response["candidates"].as_array() {
                            if let Some(candidate) = candidates.first() {
                                if let Some(content) = candidate.get("content") {
                                    if let Some(parts) = content["parts"].as_array() {
                                        for part in parts {
                                            if let Some(inline_data) = part.get("inlineData") {
                                                if let Some(data) = inline_data["data"].as_str() {
                                                    // Decode base64 audio and save
                                                    match BASE64_STANDARD.decode(data) {
                                                        Ok(audio_bytes) => {
                                                            match tokio::fs::write(&output_file, &audio_bytes).await {
                                                                Ok(_) => return format!("✅ Successfully generated speech audio and saved to: {}", output_file),
                                                                Err(e) => return format!("❌ Failed to save audio file: {}", e),
                                                            }
                                                        }
                                                        Err(e) => {
                                                            return format!(
                                                            "❌ Failed to decode audio data: {}",
                                                            e
                                                        )
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    format!("❌ No audio data found in TTS response")
                }
                Err(e) => format!("❌ Failed to read TTS response: {}", e),
            }
        }
        Ok(response) => {
            let status = response.status();
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            format!("❌ TTS API error ({}): {}", status, error_text)
        }
        Err(e) => format!("❌ Failed to call TTS API: {}", e),
    }
}

async fn execute_generate_video_script_gemini(args: &HashMap<String, Value>) -> String {
    let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("");
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("educational");
    let tone = args
        .get("tone")
        .and_then(|v| v.as_str())
        .unwrap_or("professional");

    if topic.is_empty() {
        return "❌ Error: topic is required".to_string();
    }

    // Preferred: provider chain (Qwen → NVIDIA NIM → DeepSeek). This avoids the
    // ~1h Gemini quota stall when Gemini is rate-limited.
    let prompt = build_video_script_prompt(topic, style, duration, tone);
    match crate::llm_utils::generate_video_script_best_effort(&prompt).await {
        Ok(script) => {
            let trimmed = script.trim();
            if trimmed.chars().count() < 80 {
                return format!(
                    "❌ generate_video_script failed: provider returned an empty/truncated script ({} chars). Retry with a scene-by-scene script of at least 80 characters.",
                    trimmed.chars().count()
                );
            }
            tracing::info!("✅ Video script generated via provider chain (Gemini path)");
            return format_video_script_result(topic, duration, style, tone, trimmed);
        }
        Err(e) => {
            tracing::warn!(
                "⚠️ Provider chain failed for video script ({}), falling back to Gemini",
                e
            );
        }
    }

    // Last resort: the Gemini script-tuned path.
    let api_key = match std::env::var("VIDEO_GEMINI_API_KEY")
        .or_else(|_| std::env::var("GEMINI_API_KEY"))
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    {
        Ok(key) if !key.is_empty() => key,
        _ => {
            return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
                .to_string()
        }
    };

    let gemini_client = crate::gemini_client::GeminiClient::new(api_key);

    match gemini_client
        .generate_video_script(
            style,
            topic,
            &format!("Create a {} video about {}", style, topic),
            duration as u32,
            Some(tone),
            Some(style),
        )
        .await
    {
        Ok(script) => {
            let trimmed = script.trim();
            if trimmed.chars().count() < 80 {
                format!(
                    "❌ generate_video_script failed: provider returned an empty/truncated script ({} chars). Retry with a scene-by-scene script of at least 80 characters.",
                    trimmed.chars().count()
                )
            } else {
                format_video_script_result(topic, duration, style, tone, trimmed)
            }
        }
        Err(e) => format!("❌ Failed to generate video script: {}", e),
    }
}

fn execute_create_blank_video_gemini(args: &HashMap<String, Value>) -> String {
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::utils::create_blank_video(output, duration, width, height, color).unwrap_or_else(|e| e)
}

async fn execute_submit_final_answer_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let summary = args
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("Task completed");
    let mut output_files: Vec<String> = args
        .get("output_files")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();

    // If no output_files provided, scan disk as fallback and check previous tool results
    if output_files.is_empty() {
        let parts: Vec<&str> = ctx.session_id.split('-').collect();
        let delivery_id: Option<String> = if parts.len() >= 7 {
            Some(parts[1..parts.len() - 1].join("-"))
        } else {
            None
        };
        let mut scan_dirs = vec!["outputs".to_string()];
        if let Some(ref delivery_id) = delivery_id {
            scan_dirs.push(format!("outputs/agentic_{}", delivery_id));
        }
        for dir in &scan_dirs {
            if let Ok(entries) = std::fs::read_dir(dir) {
                let mut found: Vec<String> = entries
                    .flatten()
                    .filter_map(|e| {
                        let p = e.path();
                        let ext = p.extension()?.to_str()?;
                        if matches!(
                            ext,
                            "mp4" | "webm" | "png" | "jpg" | "jpeg" | "mp3" | "wav" | "aac" | "gif"
                        ) {
                            Some(p.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect();
                found.sort_by_key(|p| std::fs::metadata(p).ok().and_then(|m| m.modified().ok()));
                found.reverse();
                if !found.is_empty() {
                    tracing::warn!(
                        auto_detected = found.len(),
                        dir = %dir,
                        "submit_final_answer found local files — should use cloud URLs"
                    );
                    output_files = found;
                    break;
                }
            }
        }
    }

    if let Some(rejection) = reject_audio_only_final(ctx, &output_files).await {
        return rejection;
    }

    let mut response = format!("✅ {}\n\n", summary);

    if !output_files.is_empty() {
        tracing::info!(
            output_count = output_files.len(),
            summary = %summary,
            "submit_final_answer emitted output artifacts (Gemini, cloud-aware)"
        );
        response.push_str("📥 **Your edited videos are ready!**\n\n");
        for file_path in &output_files {
            let file_name = std::path::Path::new(file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video.mp4");

            // Try to get a cloud URL
            let cloud_url = if file_path.starts_with("https://") {
                // Already a cloud URL from a previous tool — use it directly
                tracing::info!(url = %file_path, "submit_final_answer: using existing cloud URL");
                Some(file_path.clone())
            } else if std::path::Path::new(file_path).exists() {
                // Local file — upload to cloud
                let content_type = if file_name.ends_with(".mp4") || file_name.ends_with(".webm") {
                    "video/mp4"
                } else if file_name.ends_with(".png") {
                    "image/png"
                } else if file_name.ends_with(".jpg") || file_name.ends_with(".jpeg") {
                    "image/jpeg"
                } else if file_name.ends_with(".mp3") {
                    "audio/mpeg"
                } else {
                    "application/octet-stream"
                };
                match crate::cloud_storage::upload_local_file_to_cloud(
                    file_path,
                    content_type,
                    ctx.user_id.unwrap_or(0),
                    &ctx.session_id,
                    ctx.workflow_id,
                    &ctx.app_state,
                )
                .await
                {
                    Ok(url) => Some(url),
                    Err(e) => {
                        tracing::warn!("Failed to upload {} to cloud: {}", file_path, e);
                        None
                    }
                }
            } else {
                None
            };

            let file_id = crate::services::GeneratedArtifactService::legacy_file_id(file_name);
            response.push_str(&format!("**{}**\n", file_path));
            if let Some(url) = cloud_url {
                response.push_str(&format!("Cloud URL: {}\n", url));
                response.push_str(&format!("Download: `/api/outputs/download/{}`\n", file_id));
            } else {
                // Fallback to local hash URL if cloud upload failed
                response.push_str(&format!("Download: `/api/outputs/download/{}`\n", file_id));
                response.push_str(&format!("Stream: `/api/outputs/stream/{}`\n\n", file_id));
            }
        }
    } else {
        tracing::warn!(
            summary = %summary,
            "submit_final_answer returned without output artifacts (Gemini, cloud-aware)"
        );
    }

    response
}

/// Reject audio-only deliverables in the STATEFUL submit_final_answer paths
/// actually used by durable agent loops. The non-state handlers already did
/// this; without it an agent can finish on narration.mp3, which publish_output
/// then rejects as "NO video stream" after all 5 pipeline attempts.
async fn reject_audio_only_final<S: AsRef<str>>(
    ctx: &ToolExecutionContext,
    files: &[S],
) -> Option<String> {
    let ext_of = |raw: &str| {
        // Cloud URLs carry a presigned query string; Path::extension() on
        // "...narration.mp3?X-Amz-..." returns "mp3?X-Amz-...".
        let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
        std::path::Path::new(without_query)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let has_audio = files.iter().any(|f| {
        matches!(
            ext_of(f.as_ref()).as_str(),
            "mp3" | "wav" | "aac" | "m4a" | "ogg"
        )
    });
    if !has_audio {
        return None;
    }
    if let Some(wid) = ctx.workflow_id {
        let wtype: Option<String> =
            sqlx::query_scalar("SELECT workflow_type FROM app_workflows WHERE id = $1")
                .bind(wid)
                .fetch_optional(&ctx.app_state.db_pool)
                .await
                .ok()
                .flatten();
        // Voice-audio services legitimately deliver audio only.
        if matches!(wtype.as_deref(), Some("agentic_voice_audio")) {
            return None;
        }
    }
    let video_files: Vec<&str> = files
        .iter()
        .filter(|f| {
            matches!(
                ext_of((*f).as_ref()).as_str(),
                "mp4" | "webm" | "mov" | "mkv"
            )
        })
        .map(|f| f.as_ref())
        .collect();
    if video_files.is_empty() {
        return Some(
            "submit_final_answer REJECTED: no video stream in the output list. \
             Call hyperframes_render to build the video, then add_audio, then submit_final_answer with the muxed .mp4."
                .to_string(),
        );
    }
    // A file named .mp4 can still be an audio-only ffmpeg result. Probe local
    // videos; cloud URLs are probed by publish_output before publishing.
    let local_video_ok = video_files.iter().any(|f| {
        let without_query = f.split(['?', '#']).next().unwrap_or(f);
        if std::path::Path::new(without_query).exists() {
            crate::core::analyze_video(without_query)
                .map(|m| m.has_video)
                .unwrap_or(false)
        } else {
            true
        }
    });
    if !local_video_ok {
        return Some(
            "submit_final_answer REJECTED: the .mp4 deliverable has NO video stream (it is audio-only). \
             Pass the rendered/muxed video file, not narration.mp3."
                .to_string(),
        );
    }
    None
}

async fn execute_submit_final_answer_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let summary = args["summary"].as_str().unwrap_or("Task completed");
    let output_files = args["output_files"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();

    if let Some(rejection) = reject_audio_only_final(ctx, &output_files).await {
        return rejection;
    }

    let mut response = format!("✅ {}\n\n", summary);

    if !output_files.is_empty() {
        tracing::info!(
            output_count = output_files.len(),
            summary = %summary,
            "submit_final_answer emitted output artifacts (Claude, cloud-aware)"
        );
        response.push_str("📥 **Your edited videos are ready!**\n\n");
        for file_path in output_files {
            let file_name = std::path::Path::new(file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video.mp4");

            let cloud_url = if std::path::Path::new(file_path).exists() {
                let content_type = if file_name.ends_with(".mp4") || file_name.ends_with(".webm") {
                    "video/mp4"
                } else if file_name.ends_with(".png") {
                    "image/png"
                } else if file_name.ends_with(".jpg") || file_name.ends_with(".jpeg") {
                    "image/jpeg"
                } else if file_name.ends_with(".mp3") {
                    "audio/mpeg"
                } else {
                    "application/octet-stream"
                };
                match crate::cloud_storage::upload_local_file_to_cloud(
                    file_path,
                    content_type,
                    ctx.user_id.unwrap_or(0),
                    &ctx.session_id,
                    ctx.workflow_id,
                    &ctx.app_state,
                )
                .await
                {
                    Ok(url) => Some(url),
                    Err(e) => {
                        tracing::warn!("Failed to upload {} to cloud: {}", file_path, e);
                        None
                    }
                }
            } else {
                None
            };

            let file_id = crate::services::GeneratedArtifactService::legacy_file_id(file_name);
            response.push_str(&format!("**{}**\n", file_name));
            if let Some(url) = cloud_url {
                response.push_str(&format!("Cloud URL: {}\n", url));
                response.push_str(&format!(
                    "Download: `/api/outputs/download/{}`\n\n",
                    file_id
                ));
            } else {
                response.push_str(&format!(
                    "Download: `/api/outputs/download/{}`\n\n",
                    file_id
                ));
            }
        }
    } else {
        tracing::warn!(
            summary = %summary,
            "submit_final_answer returned without output artifacts (Claude, cloud-aware)"
        );
    }

    response
}

fn execute_submit_final_answer_gemini(args: &HashMap<String, Value>) -> String {
    let summary = args
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("Task completed");
    let output_files = args
        .get("output_files")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();

    // Reject audio-only submissions
    for f in &output_files {
        let lower = f.to_lowercase();
        if lower.ends_with(".mp3")
            || lower.ends_with(".wav")
            || lower.ends_with(".aac")
            || lower.ends_with(".ogg")
            || lower.ends_with(".flac")
        {
            return format!(
                "submit_final_answer REJECTED: '{}' is an audio file, not a video.                  This task requires a video deliverable (.mp4). Call hyperframes_render first.",
                f
            );
        }
    }

    let mut response = format!("✅ {}\n\n", summary);

    if !output_files.is_empty() {
        tracing::info!(
            output_count = output_files.len(),
            summary = %summary,
            "submit_final_answer emitted output artifacts (Gemini)"
        );
        response.push_str("📥 **Your edited videos are ready!**\n\n");
        for file_path in output_files {
            // Generate deterministic file ID from path (same as download endpoint uses)
            let file_id = generate_file_id_from_path(file_path);
            let file_name = std::path::Path::new(file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video.mp4");

            // Create download, stream, and YouTube upload URLs (frontend will convert to buttons)
            response.push_str(&format!("**{}**\n", file_name));
            response.push_str(&format!(
                "Artifact: `generated-artifact://output/{}`\n",
                file_id
            ));
            response.push_str(&format!("Download: `/api/outputs/download/{}`\n", file_id));
            response.push_str(&format!("Stream: `/api/outputs/stream/{}`\n", file_id));
            response.push_str(&format!("YouTube: `{}|{}`\n\n", file_path, file_name));
        }
    } else {
        tracing::warn!(
            summary = %summary,
            "submit_final_answer returned without output artifacts (Gemini)"
        );
    }

    response
}

// ============================================================================
// NEW TOOLS: IMAGE GENERATION & VIDEO ORCHESTRATION
// ============================================================================

/// Generate image and upload directly to cloud storage (Gemini version, with ctx)
/// Resolve image bytes for the generate_image tool: NIM FLUX.1-dev first
/// (fast, no Gemini quota), Gemini fallback. Everything timeout-bounded so a
/// hung provider fails open instead of wedging the workflow (Oct 14: traces
/// froze 20+ min inside generate_image — suspected Gemini 429/quota stall
/// with no timeout on the request).
async fn generate_image_bytes(
    prompt: &str,
    aspect_ratio: Option<&str>,
    image_size: Option<&str>,
    model: Option<&str>,
) -> Result<Vec<u8>, String> {
    if let Ok(nim_key) = std::env::var("NVIDIA_API_KEY") {
        if !nim_key.trim().is_empty() {
            match crate::nvidia_nim_client::generate_image_flux(&nim_key, prompt).await {
                Ok(bytes) => {
                    tracing::info!("🖼️ image via NIM FLUX ({} bytes)", bytes.len());
                    return Ok(bytes);
                }
                Err(e) => tracing::warn!("NIM FLUX failed ({}), falling back to Gemini", e),
            }
        }
    }
    let api_key = std::env::var("VIDEO_GEMINI_API_KEY").unwrap_or_else(|_| {
        std::env::var("GEMINI_API_KEY")
            .unwrap_or_else(|_| std::env::var("GOOGLE_API_KEY").unwrap_or_default())
    });
    if api_key.is_empty() {
        return Err("GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set".to_string());
    }
    let client = crate::gemini_client::GeminiClient::new(api_key);
    match tokio::time::timeout(
        std::time::Duration::from_secs(150),
        client.generate_image(prompt, aspect_ratio, image_size, model),
    )
    .await
    {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(format!("Gemini image generation failed: {}", e)),
        Err(_) => Err("Gemini image generation timed out after 150s".to_string()),
    }
}

async fn execute_generate_image_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("generated_image.png");
    let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str());
    let image_size = args.get("image_size").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());

    if prompt.is_empty() {
        return "❌ Error: prompt is required".to_string();
    }

    match generate_image_bytes(prompt, aspect_ratio, image_size, model).await {
        Ok(image_bytes) => {
            let output_file = ensure_outputs_directory(output_file_raw);
            let file_name = std::path::Path::new(&output_file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("generated_image.png");
            let object_key = format!(
                "generated/{}/images/{}",
                ctx.user_id.unwrap_or(0),
                file_name
            );
            let content_type = if file_name.ends_with(".png") {
                "image/png"
            } else if file_name.ends_with(".jpg") || file_name.ends_with(".jpeg") {
                "image/jpeg"
            } else if file_name.ends_with(".webp") {
                "image/webp"
            } else {
                "image/png"
            };

            // Write local file first so persist_tool_output can find it
            if let Some(parent) = std::path::Path::new(&output_file).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = tokio::fs::write(&output_file, &image_bytes).await {
                tracing::warn!("Failed to write local image file {}: {}", output_file, e);
            }

            match crate::cloud_storage::upload_bytes_to_cloud(
                image_bytes,
                &object_key,
                content_type,
                ctx.user_id.unwrap_or(0),
                &ctx.session_id,
                ctx.workflow_id,
                &ctx.app_state,
            )
            .await
            {
                Ok(url) => {
                    let file_id =
                        crate::services::GeneratedArtifactService::legacy_file_id(file_name);
                    format!(
                        "✅ Successfully generated image and uploaded to cloud: {}\n\
                         Cloud URL: {}\n\
                         Download: `/api/outputs/download/{}`",
                        file_name, url, file_id
                    )
                }
                Err(e) => {
                    format!(
                        "✅ Image generated but cloud upload failed: {}\n\
                         File: {}",
                        e, output_file
                    )
                }
            }
        }
        Err(e) => format!("❌ Failed to generate image: {}", e),
    }
}

/// Generate image and upload directly to cloud storage (Claude version, with ctx)
async fn execute_generate_image_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let prompt = args["prompt"].as_str().unwrap_or("");
    let output_file_raw = args["output_file"]
        .as_str()
        .unwrap_or("generated_image.png");
    let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str());
    let image_size = args.get("image_size").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());

    if prompt.is_empty() {
        return "❌ Error: prompt and output_file are required".to_string();
    }

    match generate_image_bytes(prompt, aspect_ratio, image_size, model).await {
        Ok(image_bytes) => {
            let file_name = std::path::Path::new(output_file_raw)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("generated_image.png");
            let object_key = format!(
                "generated/{}/images/{}",
                ctx.user_id.unwrap_or(0),
                file_name
            );
            let content_type = if file_name.ends_with(".png") {
                "image/png"
            } else if file_name.ends_with(".jpg") || file_name.ends_with(".jpeg") {
                "image/jpeg"
            } else if file_name.ends_with(".webp") {
                "image/webp"
            } else {
                "image/png"
            };

            match crate::cloud_storage::upload_bytes_to_cloud(
                image_bytes,
                &object_key,
                content_type,
                ctx.user_id.unwrap_or(0),
                &ctx.session_id,
                ctx.workflow_id,
                &ctx.app_state,
            )
            .await
            {
                Ok(url) => {
                    let file_id =
                        crate::services::GeneratedArtifactService::legacy_file_id(file_name);
                    format!(
                        "✅ Successfully generated image and uploaded to cloud: {}\n\
                         Cloud URL: {}\n\
                         Download: `/api/outputs/download/{}`",
                        file_name, url, file_id
                    )
                }
                Err(e) => {
                    let file_id =
                        crate::services::GeneratedArtifactService::legacy_file_id(file_name);
                    format!(
                        "✅ Image generated but cloud upload failed: {}\n\
                         File: {}\n\
                         Download: `/api/outputs/download/{}`",
                        e, file_name, file_id
                    )
                }
            }
        }
        Err(e) => format!("❌ Failed to generate image: {}", e),
    }
}

/// Generate image using Nano Banana Pro (Claude version)
async fn execute_generate_image_claude(args: &Value) -> String {
    let prompt = args["prompt"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");
    let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str());
    let image_size = args.get("image_size").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());

    if prompt.is_empty() || output_file.is_empty() {
        return "❌ Error: prompt and output_file are required".to_string();
    }

    let api_key = std::env::var("VIDEO_GEMINI_API_KEY").unwrap_or_else(|_| {
        std::env::var("GEMINI_API_KEY")
            .unwrap_or_else(|_| std::env::var("GOOGLE_API_KEY").unwrap_or_default())
    });

    if api_key.is_empty() {
        return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
            .to_string();
    }

    let client = crate::gemini_client::GeminiClient::new(api_key);

    match client
        .generate_image(prompt, aspect_ratio, image_size, model)
        .await
    {
        Ok(image_bytes) => match tokio::fs::write(&output_file, &image_bytes).await {
            Ok(_) => format!(
                "✅ Successfully generated image and saved to: {}",
                output_file
            ),
            Err(e) => format!("❌ Failed to save generated image: {}", e),
        },
        Err(e) => format!("❌ Failed to generate image: {}", e),
    }
}

/// Generate image using Nano Banana Pro (Gemini version)
async fn execute_generate_image_gemini(args: &HashMap<String, Value>) -> String {
    let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str());
    let image_size = args.get("image_size").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());

    if prompt.is_empty() || output_file.is_empty() {
        return "❌ Error: prompt and output_file are required".to_string();
    }

    let api_key = std::env::var("VIDEO_GEMINI_API_KEY").unwrap_or_else(|_| {
        std::env::var("GEMINI_API_KEY")
            .unwrap_or_else(|_| std::env::var("GOOGLE_API_KEY").unwrap_or_default())
    });

    if api_key.is_empty() {
        return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
            .to_string();
    }

    let client = crate::gemini_client::GeminiClient::new(api_key);

    match client
        .generate_image(prompt, aspect_ratio, image_size, model)
        .await
    {
        Ok(image_bytes) => match tokio::fs::write(&output_file, &image_bytes).await {
            Ok(_) => format!(
                "✅ Successfully generated image and saved to: {}",
                output_file
            ),
            Err(e) => format!("❌ Failed to save generated image: {}", e),
        },
        Err(e) => format!("❌ Failed to generate image: {}", e),
    }
}

/// Edit an existing image using AI (Claude version)
async fn execute_edit_image_claude(args: &Value) -> String {
    let input_image = args["input_image"].as_str().unwrap_or("");
    let prompt = args["prompt"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");
    let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());

    if input_image.is_empty() || prompt.is_empty() || output_file.is_empty() {
        return "❌ Error: input_image, prompt, and output_file are required".to_string();
    }

    let image_bytes = match tokio::fs::read(input_image).await {
        Ok(b) => b,
        Err(e) => return format!("❌ Failed to read input image '{}': {}", input_image, e),
    };

    let api_key = std::env::var("VIDEO_GEMINI_API_KEY").unwrap_or_else(|_| {
        std::env::var("GEMINI_API_KEY")
            .unwrap_or_else(|_| std::env::var("GOOGLE_API_KEY").unwrap_or_default())
    });

    if api_key.is_empty() {
        return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
            .to_string();
    }

    let client = crate::gemini_client::GeminiClient::new(api_key);

    match client
        .edit_image(prompt, &image_bytes, aspect_ratio, model)
        .await
    {
        Ok(result_bytes) => match tokio::fs::write(&output_file, &result_bytes).await {
            Ok(_) => format!("✅ Image edited and saved to: {}", output_file),
            Err(e) => format!("❌ Failed to save edited image: {}", e),
        },
        Err(e) => format!("❌ Failed to edit image: {}", e),
    }
}

/// Edit an existing image using AI (Gemini version)
async fn execute_edit_image_gemini(args: &HashMap<String, Value>) -> String {
    let input_image = args
        .get("input_image")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());

    if input_image.is_empty() || prompt.is_empty() || output_file.is_empty() {
        return "❌ Error: input_image, prompt, and output_file are required".to_string();
    }

    let image_bytes = match tokio::fs::read(input_image).await {
        Ok(b) => b,
        Err(e) => return format!("❌ Failed to read input image '{}': {}", input_image, e),
    };

    let api_key = std::env::var("VIDEO_GEMINI_API_KEY").unwrap_or_else(|_| {
        std::env::var("GEMINI_API_KEY")
            .unwrap_or_else(|_| std::env::var("GOOGLE_API_KEY").unwrap_or_default())
    });

    if api_key.is_empty() {
        return "❌ Error: GEMINI_API_KEY or GOOGLE_API_KEY environment variable not set"
            .to_string();
    }

    let client = crate::gemini_client::GeminiClient::new(api_key);

    match client
        .edit_image(prompt, &image_bytes, aspect_ratio, model)
        .await
    {
        Ok(result_bytes) => match tokio::fs::write(&output_file, &result_bytes).await {
            Ok(_) => format!("✅ Image edited and saved to: {}", output_file),
            Err(e) => format!("❌ Failed to save edited image: {}", e),
        },
        Err(e) => format!("❌ Failed to edit image: {}", e),
    }
}

// =============================================================================
// LONG-FORM VIDEO — durable segmented generation workflow
// =============================================================================

async fn execute_generate_long_form_video_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let mut object = serde_json::Map::new();
    for (key, value) in args {
        object.insert(key.clone(), value.clone());
    }
    execute_generate_long_form_video_value(&Value::Object(object), ctx).await
}

async fn execute_generate_long_form_video_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    execute_generate_long_form_video_value(args, ctx).await
}

async fn execute_generate_long_form_video_value(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let title = string_arg(args, &["title", "topic", "product_name"])
        .unwrap_or_else(|| "Long-form generated video".to_string());
    let brief = string_arg(args, &["brief", "description", "prompt"]).unwrap_or_else(|| {
        format!(
            "Create a durable segmented long-form video about {}. Use the most appropriate creative tools for each segment.",
            title
        )
    });
    let target_duration_seconds = number_arg(
        args,
        &["target_duration_seconds", "duration_seconds", "duration"],
    )
    .unwrap_or(600.0)
    .max(15.0);
    let style = string_arg(args, &["style"])
        .unwrap_or_else(|| "premium SaaS explainer, cinematic, clean motion graphics".to_string());
    let offer_type = string_arg(args, &["offer_type", "workflow_type"])
        .unwrap_or_else(|| "long_form_video".to_string());
    let reference_url = string_arg(args, &["reference_url", "url"]);

    let service_type = crate::services::normalize_to_service_type(&offer_type);
    let session_uuid = Some(ctx.session_id.clone());
    let user_id = ctx.user_id;

    let idempotency_key = Some(format!(
        "agent-long-form:{}:{}:{:.0}",
        ctx.session_id,
        idempotency_slug(&title),
        target_duration_seconds
    ));

    let delivery_id = uuid::Uuid::new_v4();

    match crate::services::AgenticServicePipeline::start(
        ctx.app_state.clone(),
        offer_type.clone(),
        crate::services::ServiceInput {
            title: title.clone(),
            brief,
            source_url: reference_url,
            style,
            duration_seconds: target_duration_seconds,
            delivery_id,
            prospect_id: None,
            session_uuid,
            user_id,
            source_table: None,
            source_record_id: None,
            idempotency_key,
            reference_images: vec![],
        nim_profile: None,
        lane: "interactive".to_string(),
        },
    )
    .await
    {
        Ok(workflow_id) => format!(
            "✅ Started agentic long-form video workflow for '{}'. Workflow ID: {}. Status URL: /api/workflows/{}/status. The agent will autonomously understand the product, generate reference images, orchestrate Blender/M animations, assemble the final video, review quality, and iterate until the output meets standards.",
            title, workflow_id, workflow_id
        ),
        Err(error) => format!("❌ Failed to start agentic long-form video workflow: {}", error),
    }
}

/// Wrapper: hashmap args → Value for clip compilation (Gemini dispatch)
async fn execute_clip_compilation_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let mut object = serde_json::Map::new();
    for (key, value) in args {
        object.insert(key.clone(), value.clone());
    }
    execute_clip_compilation_value(&Value::Object(object), ctx).await
}

/// Normalize a speaker/voice name for the VibeVoice CPU/GPU services.
///
/// The VibeVoice models ship named voice presets (embedded prompts) — the Rust
/// agent may pass any TTS voice name (ElevenLabs-style labels, "female",
/// "narrator", …). Exact preset matches pass through; anything else is mapped
/// by gender/role heuristics so an unknown name can never silently pick a
/// random preset on the service side.
pub fn normalize_vibevoice_speaker(name: &str) -> String {
    let lowered = name.trim().to_ascii_lowercase();
    const FEMALE: &[&str] = &[
        "emma",
        "grace", // VibeVoice presets (English women)
        "rachel",
        "bella",
        "emily",
        "domi",
        "elli",
        "matilda",
        "alice",
        "lisa", // ElevenLabs
        "woman",
        "women",
        "female",
        "lady",
        "girl",
        "mother",
        "female narrator",
    ];
    const MALE: &[&str] = &[
        "carter",
        "davis",
        "frank",
        "mike",
        "samuel", // VibeVoice presets (English men)
        "drew",
        "clyde",
        "adam",
        "paul",
        "arnold",
        "callum",
        "daniel",
        "ethan",
        "liam",
        "thomas",
        "harry", // ElevenLabs
        "man",
        "men",
        "male",
        "guy",
        "father",
        "male narrator",
        "news",
        "reporter",
        "deep",
        "crisp",
        "veteran",
        "hoarse",
    ];
    // Preset names for other languages (explicit requests pass through).
    const MULTILINGUAL: &[&str] = &["de", "fr", "it", "jp", "kr", "nl", "pl", "pt", "sp", "spk"];

    if FEMALE.iter().any(|p| lowered.contains(p)) {
        return "Emma".to_string();
    }
    if MALE.iter().any(|p| lowered.contains(p)) {
        return "Carter".to_string();
    }
    if MULTILINGUAL.iter().any(|p| lowered.contains(p)) {
        // Pass the request through; the service applies its own fallback order.
        return name.trim().to_string();
    }
    "Emma".to_string()
}

/// Transcribe a trimmed clip's audio via VibeVoice: returns the timed SRT
/// path (if speech found) plus a meaningful human title derived from the
/// spoken words. Falls back to (None, fallback_title) on any failure.
async fn transcribe_clip_to_srt(
    ctx: &ToolExecutionContext,
    clip_path: &std::path::Path,
    tmp_dir: &std::path::Path,
    index: usize,
    clip_duration: f64,
    fallback_title: &str,
) -> (Option<std::path::PathBuf>, String) {
    let none_with_fallback = || (None, fallback_title.to_string());
    let Some(vibevoice) = ctx.app_state.vibevoice_client.as_ref() else {
        return none_with_fallback();
    };
    // Transcriber fetches by URL — publish the raw clip to a temp R2 URL first.
    let audio_url = match crate::cloud_storage::upload_local_file_to_cloud(
        clip_path.to_str().unwrap_or(""),
        "video/mp4",
        ctx.user_id.unwrap_or(0),
        &ctx.session_id,
        ctx.workflow_id,
        &ctx.app_state,
    )
    .await
    {
        Ok(u) => u,
        Err(_) => return none_with_fallback(),
    };
    let payload = match vibevoice
        .transcribe_url(&audio_url, &[], None, None, None)
        .await
    {
        Ok(p) => p,
        Err(_) => return none_with_fallback(),
    };
    let title = clip_title_from_transcript(&payload, fallback_title);
    match build_srt_from_transcript(&payload, clip_duration) {
        Some(srt) if !srt.trim().is_empty() => {
            let srt_path = tmp_dir.join(format!("clip_{:02}.srt", index));
            match tokio::fs::write(&srt_path, srt.as_bytes()).await {
                Ok(_) => (Some(srt_path), title),
                Err(_) => (None, title),
            }
        }
        _ => (None, title),
    }
}

/// Derive a short human title for a clip from its transcript: first
/// striking phrase (up to ~8 words), title-cased. Falls back to the
/// platform highlight label when there is no speech.
fn clip_title_from_transcript(payload: &serde_json::Value, fallback: &str) -> String {
    let mut text = String::new();
    if let Some(segs) = payload.get("segments").and_then(|v| v.as_array()) {
        for seg in segs {
            if let Some(t) = seg
                .get("text")
                .or_else(|| seg.get("content"))
                .and_then(|v| v.as_str())
            {
                let t = t.trim().replace('\n', " ");
                if t.split_whitespace().count() >= 3 {
                    text = t;
                    break;
                }
            }
        }
    }
    if text.is_empty() {
        text = payload
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .replace('\n', " ");
    }
    let words: Vec<&str> = text.split_whitespace().take(8).collect();
    if words.len() < 3 {
        return fallback.to_string();
    }
    let mut title = words.join(" ");
    // Strip trailing filler words and cap length.
    for filler in [" um", " uh", " like", " you know"] {
        if let Some(stripped) = title.to_ascii_lowercase().strip_suffix(filler) {
            if stripped.split_whitespace().count() >= 3 {
                title.truncate(stripped.len());
                break;
            }
        }
    }
    if title.chars().count() > 64 {
        title = title.chars().take(61).collect::<String>() + "...";
    }
    // Title-case first letter of each word (ASCII-safe).
    title
        .split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Filesafe slug from a clip title (ascii alphanumerics, max 28 chars).
fn slugify_title(title: &str) -> String {
    let slug: String = title
        .to_ascii_lowercase()
        .chars()
        .filter_map(|c| {
            if c.is_ascii_alphanumeric() {
                Some(c)
            } else if c.is_whitespace() || c == '-' {
                Some('_')
            } else {
                None
            }
        })
        .collect();
    let slug = slug.trim_matches('_').to_string();
    slug.chars().take(28).collect()
}

/// Build SRT from a whisper-style transcript payload. Accepts segments with
/// {start|begin|from, end|finish|to, text|content}; falls back to spreading
/// the full text across the clip when no timed segments exist.
fn build_srt_from_transcript(payload: &serde_json::Value, clip_duration: f64) -> Option<String> {
    fn num(v: Option<&serde_json::Value>) -> Option<f64> {
        v.and_then(|x| x.as_f64().or_else(|| x.as_i64().map(|i| i as f64)))
    }
    fn fmt_ts(sec: f64) -> String {
        let sec = sec.max(0.0);
        let h = (sec / 3600.0).floor() as u32;
        let m = ((sec % 3600.0) / 60.0).floor() as u32;
        let s = (sec % 60.0).floor() as u32;
        let ms = ((sec * 1000.0) % 1000.0).floor() as u32;
        format!("{:02}:{:02}:{:02},{:03}", h, m, s, ms)
    }
    let mut out = String::new();
    let mut n = 0u32;
    if let Some(segs) = payload.get("segments").and_then(|v| v.as_array()) {
        for seg in segs {
            let start = num(seg
                .get("start")
                .or_else(|| seg.get("begin"))
                .or_else(|| seg.get("from")));
            let end = num(seg
                .get("end")
                .or_else(|| seg.get("finish"))
                .or_else(|| seg.get("to")));
            let text = seg
                .get("text")
                .or_else(|| seg.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .replace('\n', " ");
            if text.is_empty() {
                continue;
            }
            let (s, e) = match (start, end) {
                (Some(a), Some(b)) if b > a => (a, b),
                _ => continue,
            };
            n += 1;
            out.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                n,
                fmt_ts(s),
                fmt_ts(e),
                text
            ));
        }
    }
    if n == 0 {
        // No timed segments — spread the full transcript across the clip.
        let text = payload
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .replace('\n', " ");
        if text.is_empty() {
            return None;
        }
        let words: Vec<&str> = text.split_whitespace().collect();
        let chunks: Vec<String> = words.chunks(12).map(|c| c.join(" ")).collect();
        let per = (clip_duration / chunks.len().max(1) as f64).max(1.0);
        for (i, chunk) in chunks.iter().enumerate() {
            let s = i as f64 * per;
            let e = ((i + 1) as f64 * per).min(clip_duration.max(0.5));
            n += 1;
            out.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                n,
                fmt_ts(s),
                fmt_ts(e),
                chunk
            ));
        }
    }
    if n == 0 {
        return None;
    }
    Some(out)
}

/// Core clip compilation logic
/// Apply vertical clip-spec post-processing to a trimmed clip.
/// Converts to 9:16 (1080x1920) with blurred background, adds logo watermark,
/// transcribed segment captions (or a static title fallback), outro card with
/// the platform handle, and re-encodes to H.264/AAC.
async fn kick_post_process_clip(
    input_path: &Path,
    output_path: &Path,
    logo_path: Option<&Path>,
    streamer_name: Option<&str>,
    platform_label: &str,
    caption_text: &str,
    caption_srt: Option<&Path>,
    clip_duration: f64,
) -> Result<(), String> {
    let font = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf";
    let outro_text = match streamer_name {
        Some(name) if !name.is_empty() => format!("Watch Live on {platform_label} @{name}"),
        _ => format!("Watch Live on {platform_label}"),
    };
    let outro_start = (clip_duration - 2.0).max(0.0);

    // Build complex filtergraph dynamically based on whether logo is provided.
    // `inputs` holds paths only: the command builder below prepends `-i` for
    // every entry. Keeping "-i" in this vec produced `ffmpeg -y -i -i <path>`
    // and every clip silently fell back to the raw horizontal file.
    let mut inputs = vec![input_path.to_string_lossy().to_string()];
    let mut filter = String::from(
        // Full-bleed 9:16: cover-crop the source to exactly 1080x1920. The old
        // blurred-background fit left a 1080x608 foreground floating inside a
        // 1080x1920 frame, which reads as a repost rather than a native short.
        "[0:v]scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920,setsar=1[base]",
    );
    let mut current_label = "base";

    if let Some(logo) = logo_path {
        inputs.push(logo.to_string_lossy().to_string());
        filter.push_str(
            ";[1:v]scale='min(86,iw)':-1[logo_scaled];\
             [base][logo_scaled]overlay=40:40[with_logo]",
        );
        current_label = "with_logo";
    }

    // Captions: timed transcribed segments via SRT when available (real
    // speech, segment-timed); otherwise the static title fallback.
    if let Some(srt) = caption_srt {
        filter.push_str(&format!(
            ";[{}]subtitles='{}':force_style='FontName=DejaVu Sans Bold,FontSize=20,PrimaryColour=&HFFFFFF,OutlineColour=&H80000000,BorderStyle=1,Outline=2,Shadow=0,Alignment=2,MarginV=70'[captioned]",
            current_label,
            srt.to_string_lossy().replace('\'', "'\\\\''"),
        ));
    } else {
        let safe_caption = caption_text.replace('\'', "'\\\\''");
        filter.push_str(&format!(
            ";[{}]drawtext=text='{}':x=40:y=h-100:fontfile={}:fontsize=36:fontcolor=white:box=1:boxcolor=black@0.5:boxborderw=8[captioned]",
            current_label, safe_caption, font
        ));
    }
    current_label = "captioned";

    // Outro text (last 2 seconds)
    let safe_outro = outro_text.replace('\'', "'\\\\''");
    filter.push_str(&format!(
        ";[{}]drawtext=text='{}':x=(w-text_w)/2:y=h-200:fontfile={}:fontsize=48:fontcolor=white:box=1:boxcolor=black@0.5:boxborderw=10:enable='gte(t,{})'[vout]",
        current_label, safe_outro, font, outro_start
    ));

    // Pre-flight diagnostics (Oct 14): the Fargate ffmpeg fails with
    // banner-only stderr, so record everything about the invocation.
    let font_exists = std::path::Path::new(font).exists();
    let input_meta = std::fs::metadata(&input_path)
        .map(|m| format!("{} bytes", m.len()))
        .unwrap_or_else(|e| format!("MISSING ({})", e));
    tracing::info!(
        "🎬 PostProc preflight: font_exists={} input={} filter_len={} logo={}",
        font_exists,
        input_meta,
        filter.len(),
        logo_path.is_some(),
    );

    let mut cmd = StdCommand::new("ffmpeg");
    cmd.arg("-y");
    for input in &inputs {
        cmd.arg("-i");
        cmd.arg(input);
    }
    cmd.arg("-filter_complex");
    cmd.arg(&filter);
    cmd.arg("-map").arg("[vout]");
    cmd.arg("-map").arg("0:a?"); // optional audio
    cmd.arg("-c:v").arg("libx264");
    // preset fast + capped threads: the 2GB Fargate tasks OOM-kill medium
    // preset under concurrent attempts (Oct 14). Visual delta negligible.
    cmd.arg("-preset").arg("fast");
    cmd.arg("-threads").arg("2");
    cmd.arg("-crf").arg("18");
    cmd.arg("-c:a").arg("aac");
    cmd.arg("-b:a").arg("128k");
    cmd.arg("-r").arg("30");
    cmd.arg("-pix_fmt").arg("yuv420p");
    cmd.arg("-movflags").arg("+faststart");
    cmd.arg(output_path.to_str().unwrap_or(""));

    let output = cmd
        .output()
        .map_err(|e| format!("FFmpeg spawn failed: {}", e))?;
    if !output.status.success() {
        // Full stderr, chunked (CloudWatch + tracing handle large events;
        // previous take(2000) hid nothing — the process genuinely emits ~150
        // chars — but keep everything now that exit codes print).
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        tracing::warn!(
            "🎬 PostProc stderr ({} bytes): {}",
            stderr.len(),
            stderr.chars().take(4000).collect::<String>(),
        );
        return Err(format!(
            "Kick post-process FFmpeg failed (exit={:?}): {}",
            output.status.code(),
            stderr.chars().take(500).collect::<String>(),
        ));
    }

    Ok(())
}

/// Resolve a Kick channel URL to its latest COMPLETED VOD page URL via the
/// ytdlp service's /api/v1/resolve endpoint (kick.com/api/v2 JSON; live
/// streams excluded — see the endpoint on the service side).
async fn resolve_kick_latest_vod(channel_url: &str) -> Result<String, String> {
    let base = std::env::var("YTDLP_API_URL")
        .map_err(|_| "YTDLP_API_URL not set — cannot resolve Kick channel".to_string())?;
    let base = base.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let resp = client
        .post(format!("{base}/api/v1/resolve"))
        .json(&serde_json::json!({
            "channel_url": channel_url,
            "count": 3
        }))
        .send()
        .await
        .map_err(|e| format!("resolve request failed: {e}"))?;

    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("resolve response parse failed: {e}"))?;

    if !status.is_success() {
        let detail = body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown resolve error");
        return Err(format!("resolve HTTP {status}: {detail}"));
    }

    let url = body
        .get("urls")
        .and_then(|u| u.as_array())
        .and_then(|arr| arr.first())
        .and_then(|u| u.as_str())
        .ok_or_else(|| "resolve returned no urls".to_string())?;

    Ok(url.to_string())
}

/// Extract a Twitch channel login from a channel URL.
/// `https://www.twitch.tv/kaicenat` → `Some("kaicenat")`.
fn twitch_login_from_url(channel_url: &str) -> Option<String> {
    let parsed = url::Url::parse(channel_url).ok()?;
    let login = parsed
        .path_segments()?
        .find(|s| !s.trim().is_empty())?
        .trim()
        .to_string();
    if login.is_empty() {
        None
    } else {
        Some(login)
    }
}

/// Extract the VOD id from `https://www.twitch.tv/videos/<id>`.
fn twitch_vod_id_from_url(vod_url: &str) -> Option<String> {
    let parsed = url::Url::parse(vod_url).ok()?;
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    let pos = segments.iter().position(|segment| *segment == "videos")?;
    segments.get(pos + 1).map(|id| id.to_string())
}

/// Resolve the real channel login for a Twitch VOD URL via Helix
/// `/videos?id=`. `.../videos/2862518334` → the streamer, never the literal
/// URL path segment `videos`.
async fn resolve_twitch_vod_login(ctx: &ToolExecutionContext, vod_url: &str) -> Option<String> {
    let video_id = twitch_vod_id_from_url(vod_url)?;
    let client = ctx.app_state.twitch_client.as_ref()?;
    match client.get_video_by_id(&video_id).await {
        Ok(Some(video)) => video.user_login,
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("Twitch VOD handle lookup failed for {}: {}", vod_url, e);
            None
        }
    }
}

/// Resolve a Twitch *channel* URL to its latest archived VOD page URL via the
/// Helix API. Mirrors `resolve_kick_latest_vod` so the compilation tool accepts
/// plain channel URLs (`https://www.twitch.tv/kaicenat`) in addition to explicit
/// `/videos/<id>` URLs. Prefers the newest VOD of at least 5 minutes.
async fn resolve_twitch_latest_vod(
    ctx: &ToolExecutionContext,
    channel_url: &str,
) -> Result<String, String> {
    let client = ctx
        .app_state
        .twitch_client
        .as_ref()
        .ok_or_else(|| "Twitch client not configured".to_string())?;

    let login = twitch_login_from_url(channel_url)
        .ok_or_else(|| format!("could not parse Twitch channel from '{channel_url}'"))?;

    let channel = client
        .get_user_by_login(&login)
        .await?
        .ok_or_else(|| format!("Twitch channel '{login}' not found"))?;

    let (videos, _cursor) = client.get_videos(&channel.broadcaster_id, None, 6).await?;

    let pick = videos
        .iter()
        .find(|v| crate::twitch_client::parse_duration_secs(&v.duration) >= 300)
        .or_else(|| videos.first())
        .ok_or_else(|| format!("Twitch channel '{login}' has no archived VODs"))?;

    Ok(pick.url.clone())
}

async fn execute_clip_compilation_value(args: &Value, ctx: &ToolExecutionContext) -> String {
    let source_url = match string_arg(args, &["source_url", "url"]) {
        Some(url) => url,
        None => return r#"{"error":"source_url is required"}"#.to_string(),
    };

    // ── SOURCE BINDING (Fix 1, Sep 3 2026) ──
    // For campaign clipping workflows the source is the CAMPAIGN's source_url
    // (e.g. kick.com/kaysan) — the agent may not substitute its own. The
    // Rickroll incident: the LLM couldn't fetch Kick content and silently
    // downloaded youtube.com/watch?v=dQw4w9WgXcQ instead. Deterministic
    // rule: if the session belongs to a campaign-linked clipping workflow,
    // an agent-supplied source_url from a different host is REJECTED.
    let bound_source = match ctx.workflow_id {
        Some(wid) => {
            let bound: Option<Option<String>> = sqlx::query_scalar(
                r#"
                SELECT c.source_url
                FROM app_workflows w
                JOIN deliveries d ON d.workflow_id = w.id
                JOIN campaign_posts cp ON cp.delivery_id = d.id
                JOIN campaigns c ON c.id = cp.campaign_id
                WHERE w.id = $1
                LIMIT 1
                "#,
            )
            .bind(wid)
            .fetch_optional(&ctx.app_state.db_pool)
            .await
            .ok()
            .flatten();
            match bound {
                Some(Some(campaign_url)) if !campaign_url.trim().is_empty() => Some(campaign_url),
                _ => None,
            }
        }
        None => None,
    };
    let source_url = match &bound_source {
        Some(campaign_url) => {
            let host_matches = |u: &str| {
                let host = url::Url::parse(u)
                    .ok()
                    .and_then(|p| p.host_str().map(String::from));
                let bound_host = url::Url::parse(campaign_url)
                    .ok()
                    .and_then(|p| p.host_str().map(String::from));
                match (host, bound_host) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
                    _ => false,
                }
            };
            if host_matches(&source_url) {
                source_url
            } else {
                tracing::warn!(
                    "🚫 SOURCE BINDING: agent supplied '{}' but campaign binds '{}'. Overriding.",
                    source_url,
                    campaign_url
                );
                campaign_url.clone()
            }
        }
        None => source_url,
    };
    let clip_duration = number_arg(
        args,
        &["clip_duration_seconds", "duration_seconds", "duration"],
    )
    .unwrap_or(15.0)
    .max(5.0)
    .min(120.0);
    let max_clips = number_arg(args, &["max_clips", "count", "num_clips"])
        .unwrap_or(3.0)
        .max(1.0)
        .min(10.0) as usize;
    let include_captions =
        bool_arg(args, &["include_captions", "captions", "subtitles"]).unwrap_or(true);
    // ── KICK SPEC ENFORCEMENT (Fix 3, Sep 3 2026) ──
    // For campaign clipping workflows bound to a Kick source, the §25 spec
    // (logo, lower-third caption, vertical) is MANDATORY — not an agent
    // choice. Force kick_style=true and prefill branding from the campaign;
    // the agent can still pass explicit values for name/logo.
    // ── VERTICAL CLIP-SPEC ENFORCEMENT ──
    // For kick AND twitch sources the vertical spec (9:16, logo, transcribed
    // captions, outro+handle) is MANDATORY — not an agent choice. Other
    // sources keep the agent-controlled kick_style flag.
    // NOTE (Oct 13): detect on the EFFECTIVE source URL, not just the
    // campaign binding — sample-pack/prospect deliveries have no
    // campaign_posts row, so bound_source is None and the spec silently
    // never fired for the entire launch-test path.
    let bound_lower = bound_source.as_deref().unwrap_or("").to_ascii_lowercase();
    let effective_lower = source_url.to_ascii_lowercase();
    let mut spec_platform: Option<&str> =
        if bound_lower.contains("kick.com") || effective_lower.contains("kick.com") {
            Some("Kick")
        } else if bound_lower.contains("twitch.tv") || effective_lower.contains("twitch.tv") {
            Some("Twitch")
        } else {
            None
        };
    // Service fallback: the agent often passes an R2/presigned URL (no
    // platform marker) after the first attempt. Resolve the platform from
    // the workflow's service instead so enforcement survives URL shapes.
    let mut svc_seen = String::new();
    if spec_platform.is_none() {
        if let Some(wid) = ctx.workflow_id {
            if let Ok(row) = sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT metadata FROM app_workflows WHERE id = $1",
            )
            .bind(wid)
            .fetch_optional(&ctx.app_state.db_pool)
            .await
            {
                if let Some(meta) = row {
                    let svc = meta
                        .get("service_slug")
                        .or_else(|| meta.get("service_type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    svc_seen = svc.to_string();
                    if svc.contains("kick") {
                        spec_platform = Some("Kick");
                    } else if svc.contains("twitch") || svc == "clipping" {
                        spec_platform = Some("Twitch");
                    }
                }
            }
        }
    }
    // Session-scoped gate verdict (Oct 14): the bare "Vertical spec ON" line
    // is invisible to delivery-scoped greps. Always log the session slug.
    tracing::info!(
        "🎬 VSpecGate session={} src_host={} bound={} svc={} decision={}",
        ctx.session_id,
        url::Url::parse(&source_url)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
            .unwrap_or_else(|| "?".to_string()),
        if bound_source.is_some() {
            "some"
        } else {
            "none"
        },
        if svc_seen.is_empty() { "-" } else { &svc_seen },
        spec_platform.unwrap_or("OFF"),
    );
    let (kick_style, logo_url, streamer_name, platform_label) = match spec_platform {
        Some(platform) => {
            tracing::info!(
                "🎬 Vertical spec ON (platform={}, kick_style enforced)",
                platform
            );
            let logo_env = if platform == "Kick" {
                "KICK_DEFAULT_LOGO_URL"
            } else {
                "TWITCH_DEFAULT_LOGO_URL"
            };
            let logo = string_arg(args, &["logo_url"])
                .or_else(|| std::env::var(logo_env).ok().filter(|s| !s.is_empty()));
            let mut name = string_arg(args, &["streamer_name"]);
            if name.is_none() {
                // Prefer the campaign binding, fall back to the effective
                // source URL (sample packs have no campaign row). A VOD URL
                // has `/videos/<id>`, so its first path segment is not the
                // handle; ask Helix for the real `user_login`.
                let url = bound_source.as_deref().unwrap_or(&source_url);
                name = if platform == "Twitch" && url.contains("/videos/") {
                    resolve_twitch_vod_login(ctx, url).await
                } else {
                    twitch_login_from_url(url)
                };
            }
            (true, logo, name, platform.to_string())
        }
        None => (
            bool_arg(args, &["kick_style"]).unwrap_or(false),
            string_arg(args, &["logo_url"]),
            string_arg(args, &["streamer_name"]),
            "Kick".to_string(),
        ),
    };

    // Parse new params
    let explicit_clip_times: Option<Vec<f64>> = args
        .get("clip_times")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_f64().filter(|&t| t >= 0.0))
                .collect::<Vec<f64>>()
        })
        .filter(|times| !times.is_empty());

    let smart_selection =
        bool_arg(args, &["smart_selection"]).unwrap_or(explicit_clip_times.is_none()); // default: smart when no explicit times

    let uuid = uuid::Uuid::new_v4();
    let session_slug = ctx.session_id.replace('-', "_");
    let tmp_dir = std::path::PathBuf::from("/tmp")
        .join(format!("clip_compilation_{}_{}", session_slug, uuid));
    let _ = tokio::fs::create_dir_all(&tmp_dir).await;
    let is_kick = source_url.contains("kick.com");
    let is_twitch = source_url.contains("twitch.tv");
    // A Twitch URL that already points at a VOD (`.../videos/<id>`) needs no
    // channel→VOD resolution; only bare channel URLs do.
    let is_twitch_vod = is_twitch && source_url.contains("/videos/");
    let r2_key = format!(
        "downloads/clip_compilation/{}/{}/source.mp4",
        ctx.session_id, uuid
    );

    let download_result = if is_kick {
        // ── KICK VIA YTDLP SERVICE (Sep 4 2026) ──
        // Fargate-local yt-dlp against kick.com hangs on Cloudflare, and
        // yt-dlp's flat-playlist cannot enumerate Kick VODs (only sees the
        // live stream). The ytdlp service node CAN reach Kick: it exposes
        // POST /api/v1/resolve (kick.com/api/v2 JSON — completed VODs only,
        // live excluded). Resolve channel -> latest completed VOD, then use
        // the GENERIC service download path (same as non-Kick).
        let resolved = resolve_kick_latest_vod(&source_url).await;
        match resolved {
            Ok(vod_url) => {
                tracing::info!("🎬 Kick resolved to latest completed VOD: {}", vod_url);
                // The service's 30 strategies are YouTube-focused and cannot
                // download kick.com pages — but they DO handle direct m3u8
                // URLs (proven live). Extract the HLS stream from the VOD
                // page first; extract_stream_url rides the BrowserBase ->
                // Scrapling fallback chain.
                let stream_url = match crate::kick_vod_scraper::extract_stream_url(&vod_url).await {
                    Ok(hls) => {
                        tracing::info!("🎬 Kick VOD → HLS: {}", &hls[..hls.len().min(80)]);
                        hls
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Kick HLS extraction failed ({}), trying VOD page URL directly",
                            e
                        );
                        vod_url.clone()
                    }
                };
                let tmp_path = format!("/tmp/ytdlp_api_dl_{}", uuid);
                let result = crate::clipping::ytdlp_api_client::YtdlpApiClient::download_video(
                    &stream_url,
                    &tmp_path,
                    Some(r2_key.clone()),
                )
                .await;
                let _ = tokio::fs::remove_file(&tmp_path).await;
                result
            }
            Err(e) => Err(format!(
                "Kick VOD resolution failed ({}). Campaign source must have a completed VOD.",
                e
            )),
        }
    } else if is_twitch && !is_twitch_vod {
        // ── TWITCH CHANNEL VIA HELIX (Oct 19 2026) ──
        // Mirrors the Kick path: a bare channel URL (e.g.
        // https://www.twitch.tv/kaicenat) is resolved to its latest archived
        // VOD before download. Helix gives us a real VOD page URL, which the
        // generic ytdlp service path can stream.
        match resolve_twitch_latest_vod(ctx, &source_url).await {
            Ok(vod_url) => {
                tracing::info!("🎬 Twitch resolved to latest archived VOD: {}", vod_url);
                let tmp_path = format!("/tmp/ytdlp_api_dl_{}", uuid);
                let result = crate::clipping::ytdlp_api_client::YtdlpApiClient::download_video(
                    &vod_url,
                    &tmp_path,
                    Some(r2_key.clone()),
                )
                .await;
                let _ = tokio::fs::remove_file(&tmp_path).await;
                result
            }
            Err(e) => Err(format!(
                "Twitch VOD resolution failed ({}). Channel must have at least one archived VOD.",
                e
            )),
        }
    } else {
        tracing::info!(
            "🎬 Clip compilation: streaming {} via ytdlp api (r2_key={})",
            source_url,
            r2_key
        );
        let tmp_path = format!("/tmp/ytdlp_api_dl_{}", uuid);
        let result = crate::clipping::ytdlp_api_client::YtdlpApiClient::download_video(
            &source_url,
            &tmp_path,
            Some(r2_key.clone()),
        )
        .await;
        let _ = tokio::fs::remove_file(&tmp_path).await;
        result
    };

    let (source_for_ffmpeg, duration, r2_source_url) = match download_result {
        Ok(result) => {
            let r2_url = result.r2_url.as_deref();
            let dur = result.duration_seconds;
            match r2_url {
                Some(url) if !url.is_empty() => {
                    tracing::info!("✅ R2 source available: {}", url);
                    // Cookie health: a good download clears the failure streak.
                    crate::services::cookie_health::note_download_success(&ctx.app_state.db_pool)
                        .await;
                    (url.to_string(), dur, Some(url.to_string()))
                }
                _ => {
                    // Should not happen if R2 upload succeeded
                    return format!(r#"{{"error":"No R2 URL from download pipeline"}}"#);
                }
            }
        }
        Err(e) => {
            // Cookie health: track consecutive download failures so the admin
            // gets emailed before renders pile up (see cookie_health module).
            let err_text = e.replace('"', "'");
            // This branch previously returned without logging, so a failed
            // download was invisible in CloudWatch — the only trace was the
            // cookie-health counter. Log the source and the reason.
            tracing::error!(
                "❌ Clip-compilation download failed for {} (session={}): {}",
                source_url,
                ctx.session_id,
                err_text
            );
            crate::services::cookie_health::note_download_failure(
                &ctx.app_state.db_pool,
                &err_text,
            )
            .await;
            // Steer the model away from the fallback tools it otherwise tries
            // (auto_generate_video is hard-denied for clipping) — that used to
            // burn the rest of the run.
            return format!(
                r#"{{"error":"Failed to download video: {}","hint":"The source video could not be downloaded. FALLBACK: retry generate_clip_compilation with a different source URL or a shorter clip. Do not substitute a generated video or retry with unrelated tools — report this failure if the retry also fails."}}"#,
                err_text
            );
        }
    };

    // Validate duration via R2 ffprobe
    if duration < 10.0 {
        return format!(r#"{{"error":"Video too short ({:.1}s)"}}"#, duration);
    }

    // Determine clip start times
    let clip_starts: Vec<f64> = if let Some(times) = explicit_clip_times {
        // Use explicit timestamps from agent (LLM-driven clipping)
        times.into_iter().filter(|&t| t < duration - 1.0).collect()
    } else if smart_selection {
        // Run smart scene detection + audio energy on the source URL
        tracing::info!("🔍 Running smart clip selection on: {}", source_for_ffmpeg);
        match crate::clipping::smart_clipping::select_clip_positions(
            &source_for_ffmpeg,
            clip_duration,
            max_clips,
            None,         // no explicit times
            Some(1800.0), // max 30 min analysis window
        ) {
            Ok(positions) => {
                let times: Vec<f64> = positions.iter().map(|p| p.start_time).collect();
                tracing::info!(
                    "🎯 Smart selection picked {} positions: {:?}",
                    times.len(),
                    times
                );
                times
            }
            Err(e) => {
                tracing::warn!(
                    "⚠️ Smart selection failed ({}), falling back to even spacing",
                    e
                );
                // Fallback: even spacing
                let usable = (duration / clip_duration).floor() as usize;
                let count = max_clips.min(usable).max(1);
                let step = (duration - clip_duration) / (count as f64).max(1.0);
                (0..count).map(|i| step * (i as f64)).collect()
            }
        }
    } else {
        // Legacy even spacing
        let usable = (duration / clip_duration).floor() as usize;
        let count = max_clips.min(usable).max(1);
        let step = (duration - clip_duration) / (count as f64).max(1.0);
        (0..count).map(|i| step * (i as f64)).collect()
    };

    if clip_starts.is_empty() {
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        return r#"{"error":"No valid clip positions determined"}"#.to_string();
    }

    let mut clip_urls: Vec<String> = Vec::new();
    let mut clip_titles: Vec<String> = Vec::new();

    for (i, &start) in clip_starts.iter().enumerate() {
        let raw = format!("clip_{:02}.mp4", i + 1);
        let raw_path = tmp_dir.join(&raw);

        // Trim using FFmpeg with HTTP input (supports R2 presigned URLs natively)
        // -ss before -i for keyframe-accurate fast seek over HTTP
        let trim_ok = StdCommand::new("ffmpeg")
            .args([
                "-y",
                "-ss",
                &format!("{:.1}", start),
                "-i",
                &source_for_ffmpeg,
                "-t",
                &format!("{:.1}", clip_duration),
                "-c",
                "copy",
                raw_path.to_str().unwrap_or(""),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        if !trim_ok {
            tracing::warn!("⚠️ Clip {} trim at {:.1}s failed, skipping", i + 1, start);
            continue;
        }
        tracing::info!(
            "✂️ Clip {} trimmed at {:.1}s ({}s)",
            i + 1,
            start,
            clip_duration
        );

        let final_path = if kick_style {
            let (caption_srt, clip_title) = {
                // Real speech captions + meaningful title from transcription.
                let fallback = match &streamer_name {
                    Some(name) if !name.is_empty() => {
                        format!("{} Highlight — @{}", platform_label, name)
                    }
                    _ => format!("{} Highlight", platform_label),
                };
                transcribe_clip_to_srt(ctx, &raw_path, &tmp_dir, i + 1, clip_duration, &fallback)
                    .await
            };
            let slug = slugify_title(&clip_title);
            let kick_name = if slug.is_empty() {
                format!("clip_{:02}_clip.mp4", i + 1)
            } else {
                format!("clip_{:02}_{}.mp4", i + 1, slug)
            };
            let kick_path = tmp_dir.join(&kick_name);
            let caption = clip_title.clone();
            clip_titles.push(clip_title);

            let logo_local = if let Some(url) = &logo_url {
                if !url.is_empty() {
                    let logo_path = tmp_dir.join("logo.png");
                    match download_file_to_path(url, logo_path.to_str().unwrap_or("/tmp/logo.png"))
                        .await
                    {
                        Ok(_) => Some(logo_path),
                        Err(e) => {
                            tracing::warn!("⚠️ Logo download failed: {}", e);
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };
            tracing::info!(
                "📝 Clip {} transcription: {}",
                i + 1,
                if caption_srt.is_some() {
                    "SRT ready"
                } else {
                    "fallback (static caption)"
                }
            );

            match kick_post_process_clip(
                &raw_path,
                &kick_path,
                logo_local.as_ref().map(|p| p.as_path()),
                streamer_name.as_deref(),
                &platform_label,
                &caption,
                caption_srt.as_deref(),
                clip_duration,
            )
            .await
            {
                Ok(_) => kick_path,
                Err(e) => {
                    tracing::warn!("⚠️ Kick post-process failed ({}), using raw clip", e);
                    raw_path
                }
            }
        } else if include_captions {
            let captioned = format!("clip_{:02}_captioned.mp4", i + 1);
            let cap_path = tmp_dir.join(&captioned);
            let srt = tmp_dir.join("overlay.srt");
            let srt_content = format!(
                "1\n00:00:00,000 --> 00:{:02}:{:02},000\nClip {} — auto-generated highlight\n",
                (clip_duration as u32) / 60,
                (clip_duration as u32) % 60,
                i + 1
            );
            let _ = tokio::fs::write(&srt, srt_content.as_bytes()).await;
            StdCommand::new("ffmpeg")
                .args([
                    "-y",
                    "-i",
                    raw_path.to_str().unwrap_or(""),
                    "-vf",
                    &format!("subtitles={}", srt.to_str().unwrap_or("")),
                    "-c:a",
                    "copy",
                    cap_path.to_str().unwrap_or(""),
                ])
                .output()
                .ok();
            cap_path
        } else {
            raw_path
        };

        let url = crate::cloud_storage::upload_local_file_to_cloud(
            final_path.to_str().unwrap_or(""),
            "video/mp4",
            ctx.user_id.unwrap_or(0),
            &ctx.session_id,
            ctx.workflow_id,
            &ctx.app_state,
        )
        .await;

        match url {
            Ok(u) => {
                tracing::info!(
                    "✅ ClipDone session={} clip={} file={}",
                    ctx.session_id,
                    i + 1,
                    final_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("?"),
                );
                clip_urls.push(u);
            }
            Err(e) => tracing::warn!(
                "⚠️ Upload failed for clip {} session={}: {}",
                i + 1,
                ctx.session_id,
                e
            ),
        }
    }

    // Clean up temp dir
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

    // Clean up R2 source file if it was streamed
    if r2_source_url.is_some() {
        if let Some(r2) = ctx.app_state.r2_client.as_ref() {
            let _ = r2.delete(&r2_key).await;
            tracing::info!("🧹 Cleaned up R2 source: {}", r2_key);
        }
    }

    if clip_urls.is_empty() {
        return r#"{"error":"No clips generated successfully"}"#.to_string();
    }

    serde_json::json!({
        "clips": clip_urls,
        "count": clip_urls.len(),
        "titles": clip_titles,
        "source": source_url,
        "total_duration_seconds": duration,
        "clip_start_times": clip_starts,
    })
    .to_string()
}

fn string_arg(args: &Value, names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| args.get(*name).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn number_arg(args: &Value, names: &[&str]) -> Option<f64> {
    names
        .iter()
        .find_map(|name| args.get(*name).and_then(|v| v.as_f64()))
}

fn bool_arg(args: &Value, names: &[&str]) -> Option<bool> {
    names
        .iter()
        .find_map(|name| args.get(*name).and_then(|v| v.as_bool()))
}

fn idempotency_slug(value: &str) -> String {
    let slug: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug.split('-')
        .filter(|part| !part.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("-")
}

// =============================================================================
// AUTO_GENERATE_VIDEO — video_source dispatch (Gemini + Claude)
// =============================================================================

/// Dispatcher: routes to pexels / blender / hybrid based on video_source param.
async fn execute_auto_generate_video_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    execute_auto_generate_video_with_state_gemini_retrying(args, ctx).await
}

/// Dispatcher: Claude version.
async fn execute_auto_generate_video_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    execute_auto_generate_video_with_state_claude_retrying(args, ctx).await
}

async fn dispatch_auto_generate_video_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let video_source = args
        .get("video_source")
        .and_then(|v| v.as_str())
        .unwrap_or("blender");
    let _style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");

    let effective_source = video_source;

    let result = match effective_source {
        "blender" => execute_auto_generate_video_blender_gemini(args, ctx).await,
        "hybrid" => execute_auto_generate_video_hybrid_gemini(args, ctx).await,
        _ => execute_auto_generate_video_gemini(args).await,
    };

    // Upload generated video to cloud storage if successful
    if !result.starts_with("❌") && !result.starts_with("Error") {
        let requested = args
            .get("output_file")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let output_file = reported_output_path(&result, requested);
        if let Some(err) = check_rendered_artifact(&output_file) {
            return format!("{err}\n\n{result}");
        }
        if output_file != requested {
            tracing::info!(
                "auto_generate_video: uploading reported output path (requested={requested}, actual={output_file})"
            );
        }
        if !output_file.is_empty() && std::path::Path::new(&output_file).exists() {
            let _file_name = std::path::Path::new(&output_file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video.mp4");
            match crate::cloud_storage::upload_local_file_to_cloud(
                &output_file,
                "video/mp4",
                ctx.user_id.unwrap_or(0),
                &ctx.session_id,
                ctx.workflow_id,
                &ctx.app_state,
            )
            .await
            {
                Ok(url) => {
                    tracing::info!("auto_generate_video: uploaded to cloud → {url}");
                    // Replace local path in result with cloud URL
                    let updated = result.replace(
                        &format!("📥 Output: {output_file}"),
                        &format!("📥 Output: {url}"),
                    );
                    return updated;
                }
                Err(e) => {
                    tracing::warn!("auto_generate_video: cloud upload failed: {e}");
                }
            }
        }
    }

    result
}

async fn execute_auto_generate_video_with_state_gemini_retrying(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    const MAX_AUTO_VIDEO_QA_RETRIES: usize = 3;
    let mut current_args = args.clone();
    let original_topic = args
        .get("topic")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut best_result = String::new();
    let mut best_score = -1;
    let mut best_feedback = String::new();

    for attempt in 0..MAX_AUTO_VIDEO_QA_RETRIES {
        let result = dispatch_auto_generate_video_gemini(&current_args, ctx).await;
        let topic = current_args
            .get("topic")
            .and_then(|v| v.as_str())
            .unwrap_or(original_topic.as_str());

        if let Some(path) = extract_output_path(&result) {
            let review = crate::render_review::review_render(
                &ctx.app_state,
                &path,
                topic,
                "auto_generate_video",
                None,
            )
            .await;

            if review.score > best_score {
                best_score = review.score;
                best_feedback = review.feedback.clone();
                best_result = result.clone();
            }

            if review.pass {
                return result;
            }

            if attempt + 1 < MAX_AUTO_VIDEO_QA_RETRIES {
                let hint = review.retry_hint.unwrap_or(review.feedback);
                current_args.insert(
                    "topic".to_string(),
                    Value::String(format!("{hint}. {original_topic}")),
                );
                continue;
            }
        }

        if best_result.is_empty() {
            best_result = result.clone();
        }
        break;
    }

    if best_result.is_empty() {
        best_result = dispatch_auto_generate_video_gemini(args, ctx).await;
    }

    if best_score >= 0 {
        best_result.push_str(&format!(
            "\n\n⚠️ **QA review still flagged the best attempt (score {}/10)**\n{}",
            best_score, best_feedback
        ));
    }

    best_result
}

async fn dispatch_auto_generate_video_claude(args: &Value, ctx: &ToolExecutionContext) -> String {
    let video_source = args
        .get("video_source")
        .and_then(|v| v.as_str())
        .unwrap_or("blender");
    let _style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");

    let effective_source = video_source;

    let result = match effective_source {
        "blender" => execute_auto_generate_video_blender_claude(args, ctx).await,
        "hybrid" => execute_auto_generate_video_hybrid_claude(args, ctx).await,
        _ => execute_auto_generate_video_claude(args).await,
    };

    // Upload generated video to cloud storage if successful
    if !result.starts_with("❌") && !result.starts_with("Error") {
        let requested = args
            .get("output_file")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let output_file = reported_output_path(&result, requested);
        if let Some(err) = check_rendered_artifact(&output_file) {
            return format!("{err}\n\n{result}");
        }
        if output_file != requested {
            tracing::info!(
                "auto_generate_video (Claude): uploading reported output path (requested={requested}, actual={output_file})"
            );
        }
        if !output_file.is_empty() && std::path::Path::new(&output_file).exists() {
            match crate::cloud_storage::upload_local_file_to_cloud(
                &output_file,
                "video/mp4",
                ctx.user_id.unwrap_or(0),
                &ctx.session_id,
                ctx.workflow_id,
                &ctx.app_state,
            )
            .await
            {
                Ok(url) => {
                    tracing::info!("auto_generate_video (Claude): uploaded to cloud → {url}");
                    let updated = result.replace(
                        &format!("📥 Output: {output_file}"),
                        &format!("📥 Output: {url}"),
                    );
                    return updated;
                }
                Err(e) => {
                    tracing::warn!("auto_generate_video (Claude): cloud upload failed: {e}");
                }
            }
        }
    }

    result
}

async fn execute_auto_generate_video_with_state_claude_retrying(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    const MAX_AUTO_VIDEO_QA_RETRIES: usize = 3;
    let mut current_args = args.clone();
    let original_topic = args
        .get("topic")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut best_result = String::new();
    let mut best_score = -1;
    let mut best_feedback = String::new();

    for attempt in 0..MAX_AUTO_VIDEO_QA_RETRIES {
        let result = dispatch_auto_generate_video_claude(&current_args, ctx).await;
        let topic = current_args
            .get("topic")
            .and_then(|v| v.as_str())
            .unwrap_or(original_topic.as_str());

        if let Some(path) = extract_output_path(&result) {
            let review = crate::render_review::review_render(
                &ctx.app_state,
                &path,
                topic,
                "auto_generate_video",
                None,
            )
            .await;

            if review.score > best_score {
                best_score = review.score;
                best_feedback = review.feedback.clone();
                best_result = result.clone();
            }

            if review.pass {
                return result;
            }

            if attempt + 1 < MAX_AUTO_VIDEO_QA_RETRIES {
                let hint = review.retry_hint.unwrap_or(review.feedback);
                current_args["topic"] = Value::String(format!("{hint}. {original_topic}"));
                continue;
            }
        }

        if best_result.is_empty() {
            best_result = result.clone();
        }
        break;
    }

    if best_result.is_empty() {
        best_result = dispatch_auto_generate_video_claude(args, ctx).await;
    }

    if best_score >= 0 {
        best_result.push_str(&format!(
            "\n\n⚠️ **QA review still flagged the best attempt (score {}/10)**\n{}",
            best_score, best_feedback
        ));
    }

    best_result
}

fn extract_output_path(text: &str) -> Option<String> {
    let needle = "outputs/";
    let start = text.find(needle)?;
    let tail = &text[start..];
    let end = tail
        .find(|c: char| c.is_whitespace() || c == ')' || c == ']' || c == '"' || c == '\'')
        .unwrap_or(tail.len());
    let path = &tail[..end];
    // Accept .mp4, .mov, .mkv outputs.
    if path.ends_with(".mp4") || path.ends_with(".mov") || path.ends_with(".mkv") {
        Some(path.to_string())
    } else {
        None
    }
}

// -----------------------------------------------------------------------------
// Blender-only clip acquisition (replaces Pexels search/download steps 1-2)
// Steps 3-6 (merge, text, music, QA) are identical to the Pexels path.
// -----------------------------------------------------------------------------

async fn execute_auto_generate_video_blender_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let blender = match ctx.app_state.blender_mcp_client.as_ref() {
        Some(c) => c,
        None => return "❌ BlenderMCPServer not configured (set BLENDER_MCP_URL). Cannot use video_source='blender'.".to_string(),
    };

    let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("");
    let output_filename = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_filename);
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");
    let include_text = args
        .get("include_text_overlays")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let include_music = args
        .get("include_music")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let num_clips = args.get("num_clips").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let aspect_ratio = args
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .unwrap_or("16:9")
        .to_string();

    if topic.is_empty() || output_file.is_empty() {
        return "❌ Error: topic and output_file are required".to_string();
    }

    let num_clips = if num_clips == 0 {
        ((duration / 10.0).ceil() as usize).max(3).min(6)
    } else {
        num_clips
    };
    let clip_duration = (duration / num_clips as f64).max(5.0);

    let mut result = format!(
        "🎨 **Auto-generating video (Blender 3D) about '{}'**\n\n",
        topic
    );
    result.push_str(&format!(
        "Duration: {}s | Style: {} | Clips: {} | Source: Blender\n\n",
        duration, style, num_clips
    ));
    result.push_str("🎬 Step 1-2: Rendering custom 3D clips via BlenderMCPServer...\n");

    let mut downloaded_files: Vec<String> = Vec::new();

    for i in 0..num_clips {
        let clip_path = format!(
            "outputs/blender_clip_{}_{}.mp4",
            i,
            uuid::Uuid::new_v4()
                .to_string()
                .split('-')
                .next()
                .unwrap_or("x")
        );

        // Route educational_math style to LaTeX animation; everything else to scene
        let render_result = if style == "educational_math" {
            blender
                .generate_latex(topic, "step_by_step", clip_duration, "dark")
                .await
        } else {
            blender
                .generate_scene(topic, clip_duration, style, None)
                .await
        };

        match render_result {
            Ok(blender_path) => {
                // blender_mcp_client already downloads to outputs/; rename to our clip_path
                if blender_path != clip_path {
                    if let Err(e) = tokio::fs::rename(&blender_path, &clip_path).await {
                        // rename failed (cross-device) — try copy+delete
                        if tokio::fs::copy(&blender_path, &clip_path).await.is_ok() {
                            let _ = tokio::fs::remove_file(&blender_path).await;
                        } else {
                            result.push_str(&format!(
                                "  ⚠️ Clip {}: rename failed ({}), using original path\n",
                                i + 1,
                                e
                            ));
                            downloaded_files.push(blender_path);
                            continue;
                        }
                    }
                }
                result.push_str(&format!(
                    "  ✓ Clip {}: rendered ({:.1}s)\n",
                    i + 1,
                    clip_duration
                ));
                downloaded_files.push(clip_path);
            }
            Err(e) => {
                result.push_str(&format!("  ✗ Clip {}: render failed — {}\n", i + 1, e));
            }
        }
    }

    if downloaded_files.is_empty() {
        return format!(
            "{}❌ All Blender renders failed — check BlenderMCPServer logs",
            result
        );
    }

    result.push_str(&format!(
        "\n✅ Rendered {} clips\n\n",
        downloaded_files.len()
    ));
    finish_auto_generate_video(
        &downloaded_files,
        &output_file,
        topic,
        style,
        &aspect_ratio,
        include_text,
        include_music,
        duration,
        &mut result,
    )
    .await;
    result
}

async fn execute_auto_generate_video_blender_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    // Convert Value args to HashMap so we can reuse the Gemini blender path
    let map: HashMap<String, Value> = match args.as_object() {
        Some(obj) => obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => return "❌ Internal error: args is not an object".to_string(),
    };
    execute_auto_generate_video_blender_gemini(&map, ctx).await
}

// -----------------------------------------------------------------------------
// Hybrid: Pexels primary, Blender fallback when thumbnail score < threshold
// -----------------------------------------------------------------------------

async fn execute_auto_generate_video_hybrid_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("");
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");
    let output_filename = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_filename);
    let include_text = args
        .get("include_text_overlays")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let include_music = args
        .get("include_music")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let num_clips = args.get("num_clips").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let aspect_ratio = args
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .unwrap_or("16:9")
        .to_string();

    let num_clips = if num_clips == 0 {
        ((duration / 10.0).ceil() as usize).max(3).min(8)
    } else {
        num_clips
    };
    let clip_duration = (duration / num_clips as f64).max(5.0);

    let mut result = format!(
        "🔀 **Auto-generating video (Hybrid: Pexels + Blender) about '{}'**\n\n",
        topic
    );
    result.push_str(&format!(
        "Duration: {}s | Style: {} | Clips: {}\n\n",
        duration, style, num_clips
    ));

    let mut downloaded_files: Vec<String> = Vec::new();
    let mut used_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let search_queries = generate_search_queries_ai(
        topic,
        num_clips,
        ctx.app_state.qwen_client.as_ref(),
        ctx.app_state.deepseek_client.as_ref(),
        ctx.app_state.gemini_client.as_ref(),
    )
    .await;

    for (i, query) in search_queries.iter().enumerate().take(num_clips) {
        result.push_str(&format!(
            "  Clip {}: trying Pexels for '{}'\n",
            i + 1,
            query
        ));

        // Try Pexels first
        let mut pexels_args = HashMap::new();
        pexels_args.insert("query".to_string(), Value::String(query.clone()));
        pexels_args.insert(
            "media_type".to_string(),
            Value::String("videos".to_string()),
        );
        pexels_args.insert(
            "per_page".to_string(),
            Value::Number(serde_json::Number::from(5u64)),
        );
        let pexels_result = execute_pexels_search_gemini(&pexels_args).await;

        let mut pexels_ok = false;
        if let Ok(search_data) = serde_json::from_str::<Value>(&pexels_result) {
            if let Some(videos) = search_data["videos"].as_array() {
                let candidates: Vec<Value> = videos
                    .iter()
                    .filter_map(|v| {
                        v["id"]
                            .as_i64()
                            .filter(|id| !used_ids.contains(id))
                            .map(|_| v.clone())
                    })
                    .collect();

                let score_futures: Vec<_> = candidates
                    .iter()
                    .map(|c| {
                        let thumb = c["video_pictures"][0]["picture"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let t = topic.to_string();
                        async move {
                            if thumb.is_empty() {
                                5i32
                            } else {
                                screen_pexels_thumbnail(&thumb, &t).await
                            }
                        }
                    })
                    .collect();
                let scores: Vec<i32> = futures::future::join_all(score_futures).await;

                // Only accept Pexels clips that score >= 6 in hybrid mode (stricter than pure Pexels)
                if let Some((video, score)) =
                    candidates.iter().zip(scores.iter()).find(|(_, &s)| s >= 6)
                {
                    if let Some(vid_id) = video["id"].as_i64() {
                        used_ids.insert(vid_id);
                    }
                    if let Some(link) = video["video_files"]
                        .as_array()
                        .and_then(|f| f.first())
                        .and_then(|f| f["link"].as_str())
                    {
                        let clip_path = format!(
                            "outputs/clip_{}_{}.mp4",
                            i,
                            uuid::Uuid::new_v4().to_string().split('-').next().unwrap()
                        );
                        let mut dl_args = HashMap::new();
                        dl_args.insert("video_url".to_string(), Value::String(link.to_string()));
                        dl_args.insert("output_file".to_string(), Value::String(clip_path.clone()));
                        let dl = execute_pexels_download_video_gemini(&dl_args).await;
                        if dl.contains("✅") {
                            if verify_clip_quality(&clip_path).is_ok() {
                                result
                                    .push_str(&format!("    ✓ Pexels clip (score {}/10)\n", score));
                                downloaded_files.push(clip_path);
                                pexels_ok = true;
                            } else {
                                let _ = std::fs::remove_file(&clip_path);
                            }
                        }
                    }
                }
            }
        }

        // Fallback to Blender if Pexels failed or scored too low
        if !pexels_ok {
            result.push_str(&format!(
                "    ↳ Pexels miss — falling back to Blender render\n"
            ));
            if let Some(blender) = ctx.app_state.blender_mcp_client.as_ref() {
                let clip_path = format!(
                    "outputs/blender_fallback_{}_{}.mp4",
                    i,
                    uuid::Uuid::new_v4()
                        .to_string()
                        .split('-')
                        .next()
                        .unwrap_or("x")
                );
                match blender
                    .generate_scene(topic, clip_duration, style, None)
                    .await
                {
                    Ok(blender_path) => {
                        let _ = tokio::fs::rename(&blender_path, &clip_path).await;
                        result.push_str(&format!("    ✓ Blender fallback clip rendered\n"));
                        downloaded_files.push(clip_path);
                    }
                    Err(e) => {
                        result.push_str(&format!("    ✗ Blender fallback also failed: {}\n", e))
                    }
                }
            } else {
                result.push_str("    ✗ BlenderMCPServer not configured — skipping clip\n");
            }
        }
    }

    if downloaded_files.is_empty() {
        return format!(
            "{}❌ No clips acquired (Pexels and Blender both failed)",
            result
        );
    }

    result.push_str(&format!(
        "\n✅ Acquired {} clips\n\n",
        downloaded_files.len()
    ));
    finish_auto_generate_video(
        &downloaded_files,
        &output_file,
        topic,
        style,
        &aspect_ratio,
        include_text,
        include_music,
        duration,
        &mut result,
    )
    .await;
    result
}

async fn execute_auto_generate_video_hybrid_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let map: HashMap<String, Value> = match args.as_object() {
        Some(obj) => obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => return "❌ Internal error: args is not an object".to_string(),
    };
    execute_auto_generate_video_hybrid_gemini(&map, ctx).await
}

// -----------------------------------------------------------------------------
// Shared post-acquisition pipeline: merge → text → music → QA
// Both Blender and hybrid paths call this instead of duplicating Steps 3-6.
// -----------------------------------------------------------------------------

async fn finish_auto_generate_video(
    downloaded_files: &[String],
    output_file: &str,
    topic: &str,
    style: &str,
    aspect_ratio: &str,
    include_text: bool,
    include_music: bool,
    duration: f64,
    result: &mut String,
) {
    // Step 3: Merge with crossfade
    result.push_str("🎞️  Step 3: Merging clips with transitions...\n");
    match crate::core::merge_videos_with_transitions(downloaded_files, output_file, 0.5) {
        Ok(_) => {
            if !std::path::Path::new(output_file).exists()
                || std::fs::metadata(output_file).map(|m| m.len()).unwrap_or(0) < 1024
            {
                result.push_str("❌ Merged file missing or too small\n");
                return;
            }
            result.push_str("✅ Clips merged with crossfade transitions\n\n");
        }
        Err(e) => {
            result.push_str(&format!("❌ Failed to merge clips: {}\n", e));
            return;
        }
    }

    // Aspect ratio crop
    if aspect_ratio != "16:9" {
        let crop_filter = match aspect_ratio {
            "9:16" => "scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920",
            "1:1" => "scale=1080:1080:force_original_aspect_ratio=increase,crop=1080:1080",
            "4:3" => "scale=1440:1080:force_original_aspect_ratio=increase,crop=1440:1080",
            _ => "",
        };
        if !crop_filter.is_empty() {
            result.push_str(&format!("📐 Applying {} aspect ratio...\n", aspect_ratio));
            let cropped = format!("{}_crop.mp4", output_file.trim_end_matches(".mp4"));
            let mut cmd = StdCommand::new("ffmpeg");
            cmd.args([
                "-i",
                output_file,
                "-vf",
                crop_filter,
                "-c:a",
                "copy",
                "-y",
                &cropped,
            ]);
            if crate::utils::execute_ffmpeg_command_with_sync_timeout(cmd, Some(300)).is_ok()
                && std::path::Path::new(&cropped).exists()
            {
                let _ = std::fs::rename(&cropped, output_file);
                result.push_str(&format!("✅ Resized to {}\n\n", aspect_ratio));
            }
        }
    }

    // Step 4: Text overlay
    if include_text {
        result.push_str("📝 Step 4: Adding text overlay...\n");
        let temp_output = format!("{}_with_text.mp4", output_file.trim_end_matches(".mp4"));
        let safe_topic = topic
            .replace('\'', "\\'")
            .replace(':', "\\:")
            .replace(',', "\\,");
        let drawtext_filter = format!(
            "drawtext=text='{}':fontfile=/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf:\
            fontsize=48:fontcolor=white:x=(w-text_w)/2:y=h*0.08:\
            box=1:boxcolor=black@0.5:boxborderw=10:\
            enable='between(t,0.5,4.5)':\
            alpha='if(lt(t,1.0),(t-0.5)/0.5,if(gt(t,4.0),1-(t-4.0)/0.5,1))'",
            safe_topic
        );
        let mut cmd = StdCommand::new("ffmpeg");
        cmd.args([
            "-i",
            output_file,
            "-vf",
            &drawtext_filter,
            "-c:a",
            "copy",
            "-y",
            &temp_output,
        ]);
        match crate::utils::execute_ffmpeg_command_with_sync_timeout(cmd, Some(300)) {
            Ok(_) if std::path::Path::new(&temp_output).exists() => {
                let _ = std::fs::rename(&temp_output, output_file);
                result.push_str("✅ Text overlay added\n\n");
            }
            Err(e) => result.push_str(&format!("⚠️ Text overlay failed: {} — continuing\n\n", e)),
            _ => {}
        }
    }

    // Step 5: Background music
    if include_music {
        result.push_str("🎵 Step 5: Generating background music...\n");
        let el_key = std::env::var("ELEVEN_LABS_API_KEY").unwrap_or_default();
        if !el_key.is_empty() {
            let el_client = crate::elevenlabs_client::ElevenLabsClient::new(el_key);
            let music_prompt = format!("{} {} background music, instrumental", style, topic);
            let music_path = format!(
                "outputs/bgm_{}.mp3",
                uuid::Uuid::new_v4()
                    .to_string()
                    .split('-')
                    .next()
                    .unwrap_or("tmp")
            );
            let duration_ms = (duration * 1000.0) as u32;
            match el_client
                .generate_music_task(&music_prompt, duration_ms)
                .await
            {
                Ok(task_id) => {
                    if let Some(audio_url) = poll_music_task(&el_client, &task_id, 45).await {
                        if let Ok(bytes) = el_client.download_music(&audio_url).await {
                            if tokio::fs::write(&music_path, &bytes).await.is_ok() {
                                let mixed_path =
                                    format!("{}_audio.mp4", output_file.trim_end_matches(".mp4"));
                                if crate::audio::add_audio(output_file, &music_path, &mixed_path)
                                    .is_ok()
                                    && std::path::Path::new(&mixed_path).exists()
                                {
                                    let _ = std::fs::rename(&mixed_path, output_file);
                                    result.push_str("✅ Background music added\n\n");
                                }
                                let _ = tokio::fs::remove_file(&music_path).await;
                            }
                        }
                    } else {
                        result.push_str("⚠️ Music generation timed out\n\n");
                    }
                }
                Err(e) => result.push_str(&format!(
                    "⚠️ Music generation failed: {} — continuing\n\n",
                    e
                )),
            }
        } else {
            result.push_str("⚠️ ELEVEN_LABS_API_KEY not set — video saved without music\n\n");
        }
    }

    // Cleanup
    for file in downloaded_files {
        let _ = tokio::fs::remove_file(file).await;
    }

    result.push_str("🎉 **Video generation complete!**\n\n");
    result.push_str(&format!("📥 Output: {}\n\n", output_file));

    let qa_report = run_final_qa(output_file);
    result.push_str(&qa_report);
    result.push_str("\n🔍 **AI Content Review Required:**\n");
    result.push_str("1. Call `view_video(path)` to visually confirm content\n");
    result.push_str(
        "2. Call `review_video(path, original_request, expected_features)` for pass/fail verdict\n",
    );
}

/// Auto-generate video orchestration tool (Claude version)
async fn execute_auto_generate_video_claude(args: &Value) -> String {
    let topic = args["topic"].as_str().unwrap_or("");
    let output_filename = args["output_file"].as_str().unwrap_or("");
    // CRITICAL FIX: Save videos to outputs/ directory, not project root
    let output_file = format!("outputs/{}", output_filename);
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");
    let include_text = args
        .get("include_text_overlays")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let include_music = args
        .get("include_music")
        .and_then(|v| v.as_bool())
        .unwrap_or(true); // ✅ Default TRUE - videos MUST have audio!
    let num_clips = args.get("num_clips").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let aspect_ratio = args
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .unwrap_or("16:9")
        .to_string();

    if topic.is_empty() || output_file.is_empty() {
        return "❌ Error: topic and output_file are required".to_string();
    }

    // Calculate number of clips based on duration if not specified
    let num_clips = if num_clips == 0 {
        ((duration / 10.0).ceil() as usize).max(3).min(8)
    } else {
        num_clips
    };

    tracing::info!("🎬 auto_generate_video (Claude): Starting generation for '{}' - Duration: {}s, Clips: {}, Music: {}", topic, duration, num_clips, include_music);

    let mut result = format!("🎬 **Auto-generating video about '{}'**\n\n", topic);
    result.push_str(&format!(
        "Duration: {}s | Style: {} | Clips: {}\n\n",
        duration, style, num_clips
    ));

    // Step 1: Generate search queries via AI (with heuristic fallback)
    result.push_str("📝 Step 1: Generating AI-powered search queries...\n");
    let search_queries = generate_search_queries_ai(topic, num_clips, None, None, None).await;
    tracing::info!(
        "✅ Generated {} search queries: {:?}",
        search_queries.len(),
        search_queries.iter().take(3).collect::<Vec<_>>()
    );
    result.push_str(&format!(
        "  Queries: {}\n\n",
        search_queries
            .iter()
            .take(3)
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));

    // Load session-level used clip IDs to prevent cross-session duplicates (Fix 7)
    let session_ids_file = "outputs/.used_clip_ids.json";
    let mut used_ids: std::collections::HashSet<i64> = tokio::fs::read_to_string(session_ids_file)
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    // Step 2: Search and download clips — parallel thumbnail screening + duration accumulation
    result.push_str("🔍 Step 2: Searching Pexels for relevant clips...\n");
    let mut downloaded_files: Vec<String> = Vec::new();
    let mut downloaded_video_ids: Vec<i64> = Vec::new();
    let mut total_duration_secs = 0.0f64;
    let max_clips = num_clips.min(12);

    'query_loop_claude: for (i, query) in search_queries.iter().enumerate().take(max_clips) {
        if total_duration_secs >= duration * 0.9 {
            tracing::info!(
                "Collected {:.1}s of footage (target: {:.1}s), stopping",
                total_duration_secs,
                duration
            );
            break;
        }

        let pexels_result = execute_pexels_search_claude(&serde_json::json!({
            "query": query,
            "media_type": "videos",
            "per_page": 5
        }))
        .await;

        if let Ok(search_data) = serde_json::from_str::<Value>(&pexels_result) {
            if let Some(videos) = search_data["videos"].as_array() {
                // Filter session-level + within-call duplicates
                let candidates: Vec<Value> = videos
                    .iter()
                    .filter_map(|v| {
                        v["id"].as_i64().and_then(|id| {
                            if !used_ids.contains(&id) && !downloaded_video_ids.contains(&id) {
                                Some(v.clone())
                            } else {
                                None
                            }
                        })
                    })
                    .collect();

                if candidates.is_empty() {
                    result.push_str(&format!(
                        "  ⬜ Clip {}: all candidates already used\n",
                        i + 1
                    ));
                    continue 'query_loop_claude;
                }

                // Screen all thumbnails in parallel (Fix 5)
                let score_futures: Vec<_> = candidates
                    .iter()
                    .map(|c| {
                        let thumb = c["video_pictures"][0]["picture"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let t = topic.to_string();
                        async move {
                            if thumb.is_empty() {
                                5i32
                            } else {
                                screen_pexels_thumbnail(&thumb, &t).await
                            }
                        }
                    })
                    .collect();
                let scores: Vec<i32> = futures::future::join_all(score_futures).await;

                let selected_video = candidates.iter().zip(scores.iter())
                    .find(|(_, &score)| score >= 5)
                    .map(|(v, score)| {
                        result.push_str(&format!("  🖼️ Clip {}: thumbnail {}/10 — downloading\n", i + 1, score));
                        v.clone()
                    })
                    .or_else(|| {
                        candidates.first().map(|v| {
                            result.push_str(&format!("  ⚠️ Clip {}: no high-score thumbnail for '{}', using best available\n", i + 1, query));
                            v.clone()
                        })
                    });

                if let Some(video) = selected_video {
                    if let Some(vid_id) = video["id"].as_i64() {
                        downloaded_video_ids.push(vid_id);
                        used_ids.insert(vid_id);
                    }
                    if let Some(files) = video["video_files"].as_array() {
                        if let Some(file) = files.first() {
                            if let Some(link) = file["link"].as_str() {
                                let clip_path = format!(
                                    "outputs/clip_{}_{}.mp4",
                                    i,
                                    uuid::Uuid::new_v4().to_string().split('-').next().unwrap()
                                );

                                let download_result =
                                    execute_pexels_download_video_claude(&serde_json::json!({
                                        "video_url": link,
                                        "output_file": &clip_path
                                    }))
                                    .await;

                                if download_result.contains("✅") {
                                    match verify_clip_quality(&clip_path) {
                                        Ok(()) => {
                                            if let Ok(meta) = crate::core::analyze_video(&clip_path)
                                            {
                                                total_duration_secs += meta.duration_seconds;
                                            }
                                            downloaded_files.push(clip_path.clone());
                                            result.push_str(&format!(
                                                "  ✓ Clip {}: {} (QA passed, {:.1}s total)\n",
                                                i + 1,
                                                query,
                                                total_duration_secs
                                            ));
                                        }
                                        Err(reason) => {
                                            result.push_str(&format!(
                                                "  ✗ Clip {}: rejected ({}), skipping\n",
                                                i + 1,
                                                reason
                                            ));
                                            let _ = std::fs::remove_file(&clip_path);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let _ = tokio::fs::write(
            session_ids_file,
            serde_json::to_string(&used_ids).unwrap_or_default(),
        )
        .await;
    }

    if downloaded_files.is_empty() {
        tracing::error!("❌ auto_generate_video: Failed to download any clips from Pexels");
        return format!(
            "{}❌ Failed to download any video clips from Pexels",
            result
        );
    }

    tracing::info!(
        "✅ auto_generate_video: Successfully downloaded {} clips",
        downloaded_files.len()
    );
    result.push_str(&format!(
        "\n✅ Downloaded {} clips\n\n",
        downloaded_files.len()
    ));

    // Step 3: Merge clips with crossfade transitions (Fix 6)
    result.push_str("🎞️  Step 3: Merging clips with transitions...\n");

    match crate::core::merge_videos_with_transitions(&downloaded_files, &output_file, 0.5) {
        Ok(_) => {
            if !std::path::Path::new(&output_file).exists()
                || std::fs::metadata(&output_file)
                    .map(|m| m.len())
                    .unwrap_or(0)
                    < 1024
            {
                return format!("{}❌ Merged file missing or too small", result);
            }
            result.push_str("✅ Clips merged with crossfade transitions\n\n");
        }
        Err(e) => return format!("{}❌ Failed to merge clips: {}", result, e),
    }

    // Aspect ratio crop (Fix 8)
    if aspect_ratio != "16:9" {
        let crop_filter = match aspect_ratio.as_str() {
            "9:16" => "scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920",
            "1:1" => "scale=1080:1080:force_original_aspect_ratio=increase,crop=1080:1080",
            "4:3" => "scale=1440:1080:force_original_aspect_ratio=increase,crop=1440:1080",
            _ => "",
        };
        if !crop_filter.is_empty() {
            result.push_str(&format!("📐 Applying {} aspect ratio...\n", aspect_ratio));
            let cropped = format!("{}_crop.mp4", output_file.trim_end_matches(".mp4"));
            let mut cmd = StdCommand::new("ffmpeg");
            cmd.args([
                "-i",
                &output_file,
                "-vf",
                crop_filter,
                "-c:a",
                "copy",
                "-y",
                &cropped,
            ]);
            if crate::utils::execute_ffmpeg_command_with_sync_timeout(cmd, Some(300)).is_ok()
                && std::path::Path::new(&cropped).exists()
            {
                let _ = std::fs::rename(&cropped, &output_file);
                result.push_str(&format!("✅ Resized to {}\n\n", aspect_ratio));
            }
        }
    }

    // Step 4: Add text overlay — centered, background box, fade in/out (Fix 4)
    if include_text {
        result.push_str("📝 Step 4: Adding text overlay...\n");
        let temp_output = format!("{}_with_text.mp4", output_file.trim_end_matches(".mp4"));
        let safe_topic = topic
            .replace('\'', "\\'")
            .replace(':', "\\:")
            .replace(',', "\\,");
        let drawtext_filter = format!(
            "drawtext=text='{}':fontfile=/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf:\
            fontsize=48:fontcolor=white:x=(w-text_w)/2:y=h*0.08:\
            box=1:boxcolor=black@0.5:boxborderw=10:\
            enable='between(t,0.5,4.5)':\
            alpha='if(lt(t,1.0),(t-0.5)/0.5,if(gt(t,4.0),1-(t-4.0)/0.5,1))'",
            safe_topic
        );
        let mut cmd = StdCommand::new("ffmpeg");
        cmd.args([
            "-i",
            &output_file,
            "-vf",
            &drawtext_filter,
            "-c:a",
            "copy",
            "-y",
            &temp_output,
        ]);
        match crate::utils::execute_ffmpeg_command_with_sync_timeout(cmd, Some(300)) {
            Ok(_) if std::path::Path::new(&temp_output).exists() => {
                let _ = tokio::fs::rename(&temp_output, &output_file).await;
                result.push_str("✅ Text overlay added (centered, fade in/out)\n\n");
            }
            Err(e) => result.push_str(&format!("⚠️ Text overlay failed: {} — continuing\n\n", e)),
            _ => {}
        }
    }

    // Step 5: Generate and mix background music via ElevenLabs (Fix 2)
    if include_music {
        result.push_str("🎵 Step 5: Generating background music...\n");
        let el_key = std::env::var("ELEVEN_LABS_API_KEY").unwrap_or_default();
        if !el_key.is_empty() {
            let el_client = crate::elevenlabs_client::ElevenLabsClient::new(el_key);
            let music_prompt = format!("{} {} background music, instrumental", style, topic);
            let music_path = format!(
                "outputs/bgm_{}.mp3",
                uuid::Uuid::new_v4()
                    .to_string()
                    .split('-')
                    .next()
                    .unwrap_or("tmp")
            );
            let duration_ms = (duration * 1000.0) as u32;
            match el_client
                .generate_music_task(&music_prompt, duration_ms)
                .await
            {
                Ok(task_id) => {
                    if let Some(audio_url) = poll_music_task(&el_client, &task_id, 45).await {
                        match el_client.download_music(&audio_url).await {
                            Ok(bytes) => {
                                if tokio::fs::write(&music_path, &bytes).await.is_ok() {
                                    let mixed_path = format!(
                                        "{}_audio.mp4",
                                        output_file.trim_end_matches(".mp4")
                                    );
                                    if crate::audio::add_audio(
                                        &output_file,
                                        &music_path,
                                        &mixed_path,
                                    )
                                    .is_ok()
                                        && std::path::Path::new(&mixed_path).exists()
                                    {
                                        let _ = tokio::fs::rename(&mixed_path, &output_file).await;
                                        result.push_str("✅ Background music added\n\n");
                                    } else {
                                        result.push_str(
                                            "⚠️ Music mix failed — video saved without music\n\n",
                                        );
                                    }
                                    let _ = tokio::fs::remove_file(&music_path).await;
                                }
                            }
                            Err(e) => result.push_str(&format!(
                                "⚠️ Music download failed: {} — video saved without music\n\n",
                                e
                            )),
                        }
                    } else {
                        result.push_str(
                            "⚠️ Music generation timed out — video saved without music\n\n",
                        );
                    }
                }
                Err(e) => result.push_str(&format!(
                    "⚠️ Music generation failed: {} — video saved without music\n\n",
                    e
                )),
            }
        } else {
            result.push_str("⚠️ ELEVEN_LABS_API_KEY not set — video saved without music\n\n");
        }
    }

    // Cleanup temporary clip files
    for file in &downloaded_files {
        let _ = tokio::fs::remove_file(file).await;
    }

    tracing::info!(
        "🎉 auto_generate_video: Video generation COMPLETE - Output: {}",
        output_file
    );
    result.push_str("🎉 **Video generation complete!**\n\n");
    result.push_str(&format!("📥 Output: {}\n\n", output_file));

    // Run hardwired automated QA on the final merged video
    tracing::info!(
        "🔬 auto_generate_video: Running automated QA on {}",
        output_file
    );
    let qa_report = run_final_qa(&output_file);
    result.push_str(&qa_report);
    result.push_str("\n");

    // Instruct agent on remaining AI review steps
    result.push_str("🔍 **AI Content Review Required:**\n");
    result.push_str("The automated QA above covers technical signal quality. You must ALSO:\n");
    result.push_str(
        "1. Call `view_video(path)` to visually confirm content is relevant to the topic\n",
    );
    result.push_str(
        "2. Call `review_video(path, original_request, expected_features)` for pass/fail verdict\n",
    );
    result.push_str("3. Optionally: `measure_loudness(path)` to verify audio levels, `analyze_video_signal(path)` for color/luma analysis\n");
    result.push_str("4. If the QA report shows warnings OR the review FAILS, call auto_generate_video again with different search queries\n\n");

    result
}

/// Auto-generate video orchestration tool (Gemini version)
async fn execute_auto_generate_video_gemini(args: &HashMap<String, Value>) -> String {
    let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("");
    let output_filename = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // Ensure videos are saved to outputs/ directory
    let output_file = ensure_outputs_directory(output_filename);
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");
    let include_text = args
        .get("include_text_overlays")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let include_music = args
        .get("include_music")
        .and_then(|v| v.as_bool())
        .unwrap_or(true); // ✅ Default TRUE - videos MUST have audio!
    let num_clips = args.get("num_clips").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let aspect_ratio = args
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .unwrap_or("16:9")
        .to_string();

    if topic.is_empty() || output_file.is_empty() {
        return "❌ Error: topic and output_file are required".to_string();
    }

    // Calculate number of clips based on duration if not specified
    let num_clips = if num_clips == 0 {
        ((duration / 10.0).ceil() as usize).max(3).min(8)
    } else {
        num_clips
    };

    tracing::info!("🎬 auto_generate_video (Gemini): Starting generation for '{}' - Duration: {}s, Clips: {}, Music: {}", topic, duration, num_clips, include_music);

    let mut result = format!("🎬 **Auto-generating video about '{}'**\n\n", topic);
    result.push_str(&format!(
        "Duration: {}s | Style: {} | Clips: {}\n\n",
        duration, style, num_clips
    ));

    // Step 1: Generate search queries via AI (with heuristic fallback)
    result.push_str("📝 Step 1: Generating AI-powered search queries...\n");
    let search_queries = generate_search_queries_ai(topic, num_clips, None, None, None).await;
    tracing::info!(
        "✅ Generated {} search queries: {:?}",
        search_queries.len(),
        search_queries.iter().take(3).collect::<Vec<_>>()
    );
    result.push_str(&format!(
        "  Queries: {}\n\n",
        search_queries
            .iter()
            .take(3)
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));

    // Load session-level used clip IDs to prevent cross-session duplicates (Fix 7)
    let session_ids_file = "outputs/.used_clip_ids.json";
    let mut used_ids: std::collections::HashSet<i64> = tokio::fs::read_to_string(session_ids_file)
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    // Step 2: Search and download clips — parallel screening + duration accumulation
    result.push_str("🔍 Step 2: Searching Pexels for relevant clips...\n");
    let mut downloaded_files: Vec<String> = Vec::new();
    let mut downloaded_video_ids: Vec<i64> = Vec::new();
    let mut total_duration_secs = 0.0f64;
    let max_clips = num_clips.min(12);

    'query_loop_gemini: for (i, query) in search_queries.iter().enumerate().take(max_clips) {
        if total_duration_secs >= duration * 0.9 {
            tracing::info!(
                "Collected {:.1}s of footage (target: {:.1}s), stopping",
                total_duration_secs,
                duration
            );
            break;
        }

        let mut search_args = HashMap::new();
        search_args.insert("query".to_string(), Value::String(query.clone()));
        search_args.insert(
            "media_type".to_string(),
            Value::String("videos".to_string()),
        );
        search_args.insert(
            "per_page".to_string(),
            Value::Number(serde_json::Number::from(5)),
        );
        let pexels_result = execute_pexels_search_gemini(&search_args).await;

        if let Ok(search_data) = serde_json::from_str::<Value>(&pexels_result) {
            if let Some(videos) = search_data["videos"].as_array() {
                // Filter session-level + within-call duplicates
                let candidates: Vec<Value> = videos
                    .iter()
                    .filter_map(|v| {
                        v["id"].as_i64().and_then(|id| {
                            if !used_ids.contains(&id) && !downloaded_video_ids.contains(&id) {
                                Some(v.clone())
                            } else {
                                None
                            }
                        })
                    })
                    .collect();

                if candidates.is_empty() {
                    result.push_str(&format!(
                        "  ⬜ Clip {}: all candidates already used\n",
                        i + 1
                    ));
                    continue 'query_loop_gemini;
                }

                // Screen all thumbnails in parallel (Fix 5)
                let score_futures: Vec<_> = candidates
                    .iter()
                    .map(|c| {
                        let thumb = c["video_pictures"][0]["picture"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let t = topic.to_string();
                        async move {
                            if thumb.is_empty() {
                                5i32
                            } else {
                                screen_pexels_thumbnail(&thumb, &t).await
                            }
                        }
                    })
                    .collect();
                let scores: Vec<i32> = futures::future::join_all(score_futures).await;

                let selected_video = candidates.iter().zip(scores.iter())
                    .find(|(_, &score)| score >= 5)
                    .map(|(v, score)| {
                        result.push_str(&format!("  🖼️ Clip {}: thumbnail {}/10 — downloading\n", i + 1, score));
                        v.clone()
                    })
                    .or_else(|| {
                        candidates.first().map(|v| {
                            result.push_str(&format!("  ⚠️ Clip {}: no high-score thumbnail for '{}', using best available\n", i + 1, query));
                            v.clone()
                        })
                    });

                if let Some(video) = selected_video {
                    if let Some(vid_id) = video["id"].as_i64() {
                        downloaded_video_ids.push(vid_id);
                        used_ids.insert(vid_id);
                    }
                    if let Some(files) = video["video_files"].as_array() {
                        if let Some(file) = files.first() {
                            if let Some(link) = file["link"].as_str() {
                                let clip_path = format!(
                                    "outputs/clip_{}_{}.mp4",
                                    i,
                                    uuid::Uuid::new_v4().to_string().split('-').next().unwrap()
                                );

                                let mut download_args = HashMap::new();
                                download_args.insert(
                                    "video_url".to_string(),
                                    Value::String(link.to_string()),
                                );
                                download_args.insert(
                                    "output_file".to_string(),
                                    Value::String(clip_path.clone()),
                                );
                                let download_result =
                                    execute_pexels_download_video_gemini(&download_args).await;

                                if download_result.contains("✅") {
                                    match verify_clip_quality(&clip_path) {
                                        Ok(()) => {
                                            if let Ok(meta) = crate::core::analyze_video(&clip_path)
                                            {
                                                total_duration_secs += meta.duration_seconds;
                                            }
                                            downloaded_files.push(clip_path.clone());
                                            result.push_str(&format!(
                                                "  ✓ Clip {}: {} (QA passed, {:.1}s total)\n",
                                                i + 1,
                                                query,
                                                total_duration_secs
                                            ));
                                        }
                                        Err(reason) => {
                                            result.push_str(&format!(
                                                "  ✗ Clip {}: rejected ({}), skipping\n",
                                                i + 1,
                                                reason
                                            ));
                                            let _ = std::fs::remove_file(&clip_path);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let _ = tokio::fs::write(
            session_ids_file,
            serde_json::to_string(&used_ids).unwrap_or_default(),
        )
        .await;
    }

    if downloaded_files.is_empty() {
        tracing::error!("❌ auto_generate_video: Failed to download any clips from Pexels");
        return format!(
            "{}❌ Failed to download any video clips from Pexels",
            result
        );
    }

    tracing::info!(
        "✅ auto_generate_video: Successfully downloaded {} clips",
        downloaded_files.len()
    );
    result.push_str(&format!(
        "\n✅ Downloaded {} clips\n\n",
        downloaded_files.len()
    ));

    // Step 3: Merge clips with crossfade transitions (Fix 6)
    result.push_str("🎞️  Step 3: Merging clips with transitions...\n");

    match crate::core::merge_videos_with_transitions(&downloaded_files, &output_file, 0.5) {
        Ok(_) => {
            if !std::path::Path::new(&output_file).exists()
                || std::fs::metadata(&output_file)
                    .map(|m| m.len())
                    .unwrap_or(0)
                    < 1024
            {
                return format!("{}❌ Merged file missing or too small", result);
            }
            result.push_str("✅ Clips merged with crossfade transitions\n\n");
        }
        Err(e) => return format!("{}❌ Failed to merge clips: {}", result, e),
    }

    // Aspect ratio crop (Fix 8)
    if aspect_ratio != "16:9" {
        let crop_filter = match aspect_ratio.as_str() {
            "9:16" => "scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920",
            "1:1" => "scale=1080:1080:force_original_aspect_ratio=increase,crop=1080:1080",
            "4:3" => "scale=1440:1080:force_original_aspect_ratio=increase,crop=1440:1080",
            _ => "",
        };
        if !crop_filter.is_empty() {
            result.push_str(&format!("📐 Applying {} aspect ratio...\n", aspect_ratio));
            let cropped = format!("{}_crop.mp4", output_file.trim_end_matches(".mp4"));
            let mut cmd = StdCommand::new("ffmpeg");
            cmd.args([
                "-i",
                &output_file,
                "-vf",
                crop_filter,
                "-c:a",
                "copy",
                "-y",
                &cropped,
            ]);
            if crate::utils::execute_ffmpeg_command_with_sync_timeout(cmd, Some(300)).is_ok()
                && std::path::Path::new(&cropped).exists()
            {
                let _ = std::fs::rename(&cropped, &output_file);
                result.push_str(&format!("✅ Resized to {}\n\n", aspect_ratio));
            }
        }
    }

    // Step 4: Add text overlay — centered, background box, fade in/out (Fix 4)
    if include_text {
        result.push_str("📝 Step 4: Adding text overlay...\n");
        let temp_output = format!("{}_with_text.mp4", output_file.trim_end_matches(".mp4"));
        let safe_topic = topic
            .replace('\'', "\\'")
            .replace(':', "\\:")
            .replace(',', "\\,");
        let drawtext_filter = format!(
            "drawtext=text='{}':fontfile=/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf:\
            fontsize=48:fontcolor=white:x=(w-text_w)/2:y=h*0.08:\
            box=1:boxcolor=black@0.5:boxborderw=10:\
            enable='between(t,0.5,4.5)':\
            alpha='if(lt(t,1.0),(t-0.5)/0.5,if(gt(t,4.0),1-(t-4.0)/0.5,1))'",
            safe_topic
        );
        let mut cmd = StdCommand::new("ffmpeg");
        cmd.args([
            "-i",
            &output_file,
            "-vf",
            &drawtext_filter,
            "-c:a",
            "copy",
            "-y",
            &temp_output,
        ]);
        match crate::utils::execute_ffmpeg_command_with_sync_timeout(cmd, Some(300)) {
            Ok(_) if std::path::Path::new(&temp_output).exists() => {
                let _ = tokio::fs::rename(&temp_output, &output_file).await;
                result.push_str("✅ Text overlay added (centered, fade in/out)\n\n");
            }
            Err(e) => result.push_str(&format!("⚠️ Text overlay failed: {} — continuing\n\n", e)),
            _ => {}
        }
    }

    // Step 5: Generate and mix background music via ElevenLabs (Fix 2)
    if include_music {
        result.push_str("🎵 Step 5: Generating background music...\n");
        let el_key = std::env::var("ELEVEN_LABS_API_KEY").unwrap_or_default();
        if !el_key.is_empty() {
            let el_client = crate::elevenlabs_client::ElevenLabsClient::new(el_key);
            let music_prompt = format!("{} {} background music, instrumental", style, topic);
            let music_path = format!(
                "outputs/bgm_{}.mp3",
                uuid::Uuid::new_v4()
                    .to_string()
                    .split('-')
                    .next()
                    .unwrap_or("tmp")
            );
            let duration_ms = (duration * 1000.0) as u32;
            match el_client
                .generate_music_task(&music_prompt, duration_ms)
                .await
            {
                Ok(task_id) => {
                    if let Some(audio_url) = poll_music_task(&el_client, &task_id, 45).await {
                        match el_client.download_music(&audio_url).await {
                            Ok(bytes) => {
                                if tokio::fs::write(&music_path, &bytes).await.is_ok() {
                                    let mixed_path = format!(
                                        "{}_audio.mp4",
                                        output_file.trim_end_matches(".mp4")
                                    );
                                    if crate::audio::add_audio(
                                        &output_file,
                                        &music_path,
                                        &mixed_path,
                                    )
                                    .is_ok()
                                        && std::path::Path::new(&mixed_path).exists()
                                    {
                                        let _ = tokio::fs::rename(&mixed_path, &output_file).await;
                                        result.push_str("✅ Background music added\n\n");
                                    } else {
                                        result.push_str(
                                            "⚠️ Music mix failed — video saved without music\n\n",
                                        );
                                    }
                                    let _ = tokio::fs::remove_file(&music_path).await;
                                }
                            }
                            Err(e) => result.push_str(&format!(
                                "⚠️ Music download failed: {} — video saved without music\n\n",
                                e
                            )),
                        }
                    } else {
                        result.push_str(
                            "⚠️ Music generation timed out — video saved without music\n\n",
                        );
                    }
                }
                Err(e) => result.push_str(&format!(
                    "⚠️ Music generation failed: {} — video saved without music\n\n",
                    e
                )),
            }
        } else {
            result.push_str("⚠️ ELEVEN_LABS_API_KEY not set — video saved without music\n\n");
        }
    }

    // Cleanup temporary clip files
    for file in &downloaded_files {
        let _ = tokio::fs::remove_file(file).await;
    }

    tracing::info!(
        "🎉 auto_generate_video: Video generation COMPLETE - Output: {}",
        output_file
    );
    result.push_str("🎉 **Video generation complete!**\n\n");
    result.push_str(&format!("📥 Output: {}\n\n", output_file));

    // Run hardwired automated QA on the final merged video
    tracing::info!(
        "🔬 auto_generate_video: Running automated QA on {}",
        output_file
    );
    let qa_report = run_final_qa(&output_file);
    result.push_str(&qa_report);
    result.push_str("\n");

    // Instruct agent on remaining AI review steps
    result.push_str("🔍 **AI Content Review Required:**\n");
    result.push_str("The automated QA above covers technical signal quality. You must ALSO:\n");
    result.push_str(
        "1. Call `view_video(path)` to visually confirm content is relevant to the topic\n",
    );
    result.push_str(
        "2. Call `review_video(path, original_request, expected_features)` for pass/fail verdict\n",
    );
    result.push_str("3. Optionally: `measure_loudness(path)` to verify audio levels, `analyze_video_signal(path)` for color/luma analysis\n");
    result.push_str("4. If the QA report shows warnings OR the review FAILS, call auto_generate_video again with different search queries\n\n");

    result
}

// ─────────────────────────────────────────────────────────────────────────────
// Option A pipeline tools — agentic video generation workflow
// ─────────────────────────────────────────────────────────────────────────────

/// Generate diverse Pexels search queries from a high-level video topic (Claude).
fn execute_generate_video_queries_claude(args: &Value) -> String {
    let topic = args["topic"].as_str().unwrap_or("");
    if topic.is_empty() {
        return "❌ Error: topic is required".to_string();
    }
    let num = args
        .get("num_queries")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as usize;
    let queries = generate_search_queries_fallback(topic, num);
    match serde_json::to_string_pretty(&queries) {
        Ok(json) => format!(
            "🔍 Generated {} search queries for topic '{}':\n{}",
            queries.len(),
            topic,
            json
        ),
        Err(e) => format!("❌ Failed to serialize queries: {}", e),
    }
}

/// Generate diverse Pexels search queries from a high-level video topic (Gemini).
fn execute_generate_video_queries_gemini(args: &HashMap<String, Value>) -> String {
    let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("");
    if topic.is_empty() {
        return "❌ Error: topic is required".to_string();
    }
    let num = args
        .get("num_queries")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as usize;
    let queries = generate_search_queries_fallback(topic, num);
    match serde_json::to_string_pretty(&queries) {
        Ok(json) => format!(
            "🔍 Generated {} search queries for topic '{}':\n{}",
            queries.len(),
            topic,
            json
        ),
        Err(e) => format!("❌ Failed to serialize queries: {}", e),
    }
}

/// Download a Pexels thumbnail URL and score relevance with NVIDIA NIM vision
/// through the standard model fallback chain (Gemini only as last resort).
async fn execute_analyze_pexels_thumbnail_claude(args: &Value) -> String {
    let thumbnail_url = args["thumbnail_url"].as_str().unwrap_or("");
    let topic = args
        .get("topic")
        .and_then(|v| v.as_str())
        .unwrap_or("video content");
    if thumbnail_url.is_empty() {
        return "❌ Error: thumbnail_url is required".to_string();
    }

    // Download thumbnail bytes
    let image_bytes = match reqwest::get(thumbnail_url).await {
        Ok(resp) => match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => return format!("❌ Failed to read thumbnail bytes: {}", e),
        },
        Err(e) => return format!("❌ Failed to fetch thumbnail: {}", e),
    };

    let prompt = format!(
        "I am building a video about: \"{topic}\". \
        Look at this thumbnail image and answer: \
        1) What does it show? (1-2 sentences) \
        2) Relevance score 1-10 for the topic (10 = perfect match). \
        Format: DESCRIPTION: <text> | SCORE: <number>"
    );

    format!(
        "🖼️ Thumbnail analysis for topic '{topic}':\n{}",
        analyze_image_gemini_nim_fallback(&image_bytes, &prompt, None).await
    )
}

/// Download a Pexels thumbnail URL and score relevance with NVIDIA NIM vision
/// through the standard model fallback chain (Gemini dispatch arm).
async fn execute_analyze_pexels_thumbnail_gemini(args: &HashMap<String, Value>) -> String {
    let thumbnail_url = args
        .get("thumbnail_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let topic = args
        .get("topic")
        .and_then(|v| v.as_str())
        .unwrap_or("video content");
    if thumbnail_url.is_empty() {
        return "❌ Error: thumbnail_url is required".to_string();
    }

    let image_bytes = match reqwest::get(thumbnail_url).await {
        Ok(resp) => match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => return format!("❌ Failed to read thumbnail bytes: {}", e),
        },
        Err(e) => return format!("❌ Failed to fetch thumbnail: {}", e),
    };

    let prompt = format!(
        "I am building a video about: \"{topic}\". \
        Look at this thumbnail image and answer: \
        1) What does it show? (1-2 sentences) \
        2) Relevance score 1-10 for the topic (10 = perfect match). \
        Format: DESCRIPTION: <text> | SCORE: <number>"
    );

    format!(
        "🖼️ Thumbnail analysis for topic '{topic}':\n{}",
        analyze_image_gemini_nim_fallback(&image_bytes, &prompt, None).await
    )
}

/// Expose verify_clip_quality as an agent-callable tool (Claude).
fn execute_verify_clip_quality_tool_claude(args: &Value) -> String {
    let file_path = args["file_path"].as_str().unwrap_or("");
    if file_path.is_empty() {
        return "❌ Error: file_path is required".to_string();
    }
    match verify_clip_quality(file_path) {
        Ok(()) => format!("✅ QA passed: '{}' is a valid, usable clip", file_path),
        Err(reason) => format!("❌ QA failed: {} — reason: {}", file_path, reason),
    }
}

/// Expose verify_clip_quality as an agent-callable tool (Gemini).
fn execute_verify_clip_quality_tool_gemini(args: &HashMap<String, Value>) -> String {
    let file_path = args.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
    if file_path.is_empty() {
        return "❌ Error: file_path is required".to_string();
    }
    match verify_clip_quality(file_path) {
        Ok(()) => format!("✅ QA passed: '{}' is a valid, usable clip", file_path),
        Err(reason) => format!("❌ QA failed: {} — reason: {}", file_path, reason),
    }
}

/// Returns true if the path is a cloud URL (FFmpeg reads HTTP/R2 URLs natively).
fn is_cloud_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://") || path.starts_with("r2://")
}

/// Run the full automated QA suite on a video file and return the report (Claude).
fn execute_run_video_qa_claude(args: &Value) -> String {
    let file_path = args["file_path"].as_str().unwrap_or("");
    if file_path.is_empty() {
        return "❌ Error: file_path is required".to_string();
    }
    if !is_cloud_url(file_path) && !std::path::Path::new(file_path).exists() {
        return format!("❌ File not found: {}", file_path);
    }
    run_final_qa(file_path)
}

/// Run the full automated QA suite on a video file and return the report (Gemini).
fn execute_run_video_qa_gemini(args: &HashMap<String, Value>) -> String {
    let file_path = args.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
    if file_path.is_empty() {
        return "❌ Error: file_path is required".to_string();
    }
    if !is_cloud_url(file_path) && !std::path::Path::new(file_path).exists() {
        return format!("❌ File not found: {}", file_path);
    }
    run_final_qa(file_path)
}

/// Option B: Download a Pexels video thumbnail and ask Gemini (or NIM vision) to score its relevance 1-10.
/// Returns the score, or 5 (neutral / proceed) if both are unavailable.
async fn screen_pexels_thumbnail(thumbnail_url: &str, topic: &str) -> i32 {
    let image_bytes = match reqwest::get(thumbnail_url).await {
        Ok(r) => match r.bytes().await {
            Ok(b) => b.to_vec(),
            Err(_) => return 5,
        },
        Err(_) => return 5,
    };

    let prompt = format!(
        "Video topic: \"{topic}\". \
        Rate how relevant this thumbnail is for that topic, from 1 (completely unrelated) \
        to 10 (perfect match). Reply with ONLY a single integer, nothing else."
    );

    let response = analyze_image_gemini_nim_fallback(&image_bytes, &prompt, None).await;

    // Extract the first 1-2 digit number from the response
    let digits: String = response
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(2)
        .collect();
    digits.parse::<i32>().unwrap_or(5).min(10).max(1)
}

/// Lightweight FFmpeg-based quality check for a freshly downloaded Pexels clip.
/// Returns Ok(()) if the clip passes all checks, Err(reason) if it should be discarded.
/// Checks: (1) duration > 1.0s, (2) no significant frozen frames, (3) no significant black frames.
fn verify_clip_quality(clip_path: &str) -> Result<(), String> {
    // Check 1: Duration > 1 second (catches zero-length / corrupt downloads)
    match crate::core::analyze_video(clip_path) {
        Ok(meta) => {
            if meta.duration_seconds <= 1.0 {
                return Err(format!("clip too short ({:.2}s)", meta.duration_seconds));
            }
        }
        Err(e) => return Err(format!("could not read clip metadata: {}", e)),
    }

    // Check 2: Frozen frames — 1.5s window to avoid false positives on brief static shots
    match crate::visual::detect_frozen_frames(clip_path, -60.0, 1.5) {
        Ok(report) if !report.to_lowercase().contains("no frozen") && report.contains("freeze") => {
            return Err(format!(
                "frozen frames detected: {}",
                &report[..report.len().min(120)]
            ));
        }
        Err(e) => tracing::warn!(
            "verify_clip_quality: frozen frame check skipped (non-fatal): {}",
            e
        ),
        _ => {}
    }

    // Check 3: Black frames — 1.0s window
    match crate::visual::detect_black_frames(clip_path, 1.0, 0.98, 0.10) {
        Ok(report)
            if !report.to_lowercase().contains("no black") && report.contains("black_start") =>
        {
            return Err(format!(
                "black frames detected: {}",
                &report[..report.len().min(120)]
            ));
        }
        Err(e) => tracing::warn!(
            "verify_clip_quality: black frame check skipped (non-fatal): {}",
            e
        ),
        _ => {}
    }

    Ok(())
}

/// Run a structured QA suite on the final merged video using FFmpeg analysis tools.
/// Returns a formatted multi-line report string to embed in the agent's response.
fn run_final_qa(output_file: &str) -> String {
    let mut qa = String::from("📊 **Automated QA Report:**\n");

    // QA 1: Video metadata (duration, resolution, fps, format, size)
    match crate::core::analyze_video(output_file) {
        Ok(meta) => {
            qa.push_str(&format!(
                "  • Duration: {:.1}s | Resolution: {}x{} | FPS: {:.1} | Format: {} | Size: {:.1}MB | Audio: {}\n",
                meta.duration_seconds,
                meta.width,
                meta.height,
                meta.fps,
                meta.format,
                meta.file_size_mb,
                if meta.has_audio { "✓" } else { "✗ (silent)" },
            ));
            if meta.duration_seconds < 2.0 {
                qa.push_str("  ⚠️ WARNING: Final video is very short (<2s) — merge may have failed silently\n");
            }
            if meta.width == 0 || meta.height == 0 {
                qa.push_str("  ⚠️ WARNING: Could not detect video resolution\n");
            }
        }
        Err(e) => qa.push_str(&format!("  ⚠️ Metadata check failed: {}\n", e)),
    }

    // QA 2: Frozen frames in final output (2.0s window — more lenient after merge transitions)
    match crate::visual::detect_frozen_frames(output_file, -60.0, 2.0) {
        Ok(report) if !report.to_lowercase().contains("no frozen") && report.contains("freeze") => {
            qa.push_str(&format!(
                "  ⚠️ Frozen frames detected: {}\n",
                &report[..report.len().min(200)]
            ));
        }
        Ok(_) => qa.push_str("  ✓ No frozen frames\n"),
        Err(e) => qa.push_str(&format!("  ⚠️ Frozen frame check error: {}\n", e)),
    }

    // QA 3: Black frames in final output
    match crate::visual::detect_black_frames(output_file, 2.0, 0.98, 0.10) {
        Ok(report)
            if !report.to_lowercase().contains("no black") && report.contains("black_start") =>
        {
            qa.push_str(&format!(
                "  ⚠️ Black frames detected: {}\n",
                &report[..report.len().min(200)]
            ));
        }
        Ok(_) => qa.push_str("  ✓ No black frames\n"),
        Err(e) => qa.push_str(&format!("  ⚠️ Black frame check error: {}\n", e)),
    }

    // QA 4: Scene change count (verifies editing continuity)
    match crate::core::detect_scene_changes(output_file, 40.0) {
        Ok(report) => qa.push_str(&format!(
            "  • Scene analysis: {}\n",
            &report[..report.len().min(300)]
        )),
        Err(e) => qa.push_str(&format!("  ⚠️ Scene analysis error: {}\n", e)),
    }

    qa
}

/// AI-powered search query generation using the fallback chain (Qwen first).
/// Pass `None` for all clients to skip AI and use heuristic fallback.
async fn generate_search_queries_ai(
    topic: &str,
    num_queries: usize,
    qwen: Option<&crate::qwen_client::QwenClient>,
    deepseek: Option<&crate::deepseek_client::DeepSeekClient>,
    gemini: Option<&crate::gemini_client::GeminiClient>,
) -> Vec<String> {
    let prompt = format!(
        "Generate exactly {num_queries} diverse Pexels stock video search queries for this topic: \"{topic}\".\n\
         Rules:\n\
         - Each query is 2-4 words, specific and visual (something a camera would capture)\n\
         - Cover different visual aspects of the topic across queries for variety\n\
         - Avoid abstract concepts; focus on concrete visual scenes\n\
         - Output ONLY the queries, one per line, no numbering, no extra text."
    );
    match crate::llm_utils::generate_text_fast(qwen, deepseek, gemini, &prompt).await {
        Ok(response) => {
            let queries: Vec<String> = response
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && l.len() > 3)
                .take(num_queries)
                .collect();
            if queries.len() >= num_queries.min(2) {
                tracing::info!(
                    "✅ AI generated {} search queries: {:?}",
                    queries.len(),
                    queries.iter().take(3).collect::<Vec<_>>()
                );
                queries
            } else {
                tracing::warn!("⚠️ AI query generation returned too few results, using fallback");
                generate_search_queries_fallback(topic, num_queries)
            }
        }
        Err(e) => {
            tracing::warn!("⚠️ AI query generation failed ({}), using fallback", e);
            generate_search_queries_fallback(topic, num_queries)
        }
    }
}

/// Poll an ElevenLabs music generation task until completed or timeout
async fn poll_music_task(
    client: &crate::elevenlabs_client::ElevenLabsClient,
    task_id: &str,
    max_attempts: u32,
) -> Option<String> {
    for attempt in 0..max_attempts {
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
        match client.get_music_status(task_id).await {
            Ok(status) => match status.status.as_str() {
                "completed" => return status.audio_url,
                "failed" => {
                    tracing::warn!("🎵 Music generation failed at attempt {}", attempt);
                    return None;
                }
                _ => {
                    tracing::debug!(
                        "🎵 Music generation in progress... ({}/{})",
                        attempt + 1,
                        max_attempts
                    );
                }
            },
            Err(e) => tracing::warn!("🎵 Music status poll error: {}", e),
        }
    }
    None
}

/// Helper function to generate search queries based on topic with intelligent keyword extraction (fallback)
fn generate_search_queries_fallback(topic: &str, num_queries: usize) -> Vec<String> {
    // INTELLIGENT APPROACH: Extract core concepts and generate DIVERSE queries
    // For "marketplace for social media accounts" → Extract: marketplace, business, digital, technology

    // Extract key concepts (simple heuristic-based for now)
    let keywords = extract_key_concepts(topic);

    // Generate diverse search queries using extracted keywords
    let mut queries = Vec::new();

    // Combine keywords creatively for diversity
    if keywords
        .iter()
        .any(|k| k == "marketplace" || k == "buying" || k == "selling")
    {
        queries.push("business meeting professional handshake".to_string());
        queries.push("online shopping ecommerce technology".to_string());
        queries.push("digital marketplace office modern".to_string());
        queries.push("startup entrepreneur presentation".to_string());
        queries.push("business people networking office".to_string());
    } else if keywords
        .iter()
        .any(|k| k == "technology" || k == "digital" || k == "tech")
    {
        queries.push("technology digital innovation".to_string());
        queries.push("modern office tech startup".to_string());
        queries.push("computer programming coding".to_string());
    } else if keywords
        .iter()
        .any(|k| k == "book" || k == "reading" || k == "review")
    {
        queries.push("person reading book library".to_string());
        queries.push("bookshelf books cozy".to_string());
        queries.push("reading glasses notebook".to_string());
    } else {
        // Generic fallback - extract first few words
        let words: Vec<&str> = topic.split_whitespace().take(3).collect();
        let short_query = words.join(" ");
        queries.push(format!("{} professional", short_query));
        queries.push(format!("{} modern business", short_query));
        queries.push(format!("{} cinematic", short_query));
    }

    // Ensure we have enough queries
    while queries.len() < num_queries {
        queries.push("business professional modern".to_string());
    }

    queries.into_iter().take(num_queries).collect()
}

/// Extract key concepts from topic description
fn extract_key_concepts(topic: &str) -> Vec<String> {
    let topic_lower = topic.to_lowercase();
    let mut concepts = Vec::new();

    // Business keywords
    if topic_lower.contains("marketplace") {
        concepts.push("marketplace".to_string());
    }
    if topic_lower.contains("buying") || topic_lower.contains("selling") {
        concepts.push("buying".to_string());
    }
    if topic_lower.contains("business") {
        concepts.push("business".to_string());
    }
    if topic_lower.contains("professional") {
        concepts.push("professional".to_string());
    }

    // Tech keywords
    if topic_lower.contains("technology") || topic_lower.contains("tech") {
        concepts.push("technology".to_string());
    }
    if topic_lower.contains("digital") {
        concepts.push("digital".to_string());
    }
    if topic_lower.contains("online") {
        concepts.push("online".to_string());
    }
    if topic_lower.contains("social media") {
        concepts.push("social_media".to_string());
    }

    // Content keywords
    if topic_lower.contains("book") || topic_lower.contains("reading") {
        concepts.push("book".to_string());
    }
    if topic_lower.contains("coffee") || topic_lower.contains("cafe") {
        concepts.push("coffee".to_string());
    }
    if topic_lower.contains("fitness") || topic_lower.contains("gym") {
        concepts.push("fitness".to_string());
    }

    concepts
}

// ============================================================================
// VIDEO VIEWING & REVIEW TOOLS
// ============================================================================

/// View video by retrieving vectorized embeddings - WITH AppState (Claude version)
async fn execute_view_video_with_state_claude(args: &Value, ctx: &ToolExecutionContext) -> String {
    let video_path_input = args["video_path"]
        .as_str()
        .or_else(|| args["video_path_or_url"].as_str())
        .unwrap_or("");

    if video_path_input.is_empty() {
        return "❌ Error: video_path is required".to_string();
    }

    // Resolve file path - cloud URL → lookup original local path, else try local paths
    let video_path = if video_path_input.starts_with("http://")
        || video_path_input.starts_with("https://")
    {
        match sqlx::query_scalar::<_, String>(
            "SELECT file_path FROM output_videos WHERE r2_url = $1 LIMIT 1",
        )
        .bind(video_path_input)
        .fetch_optional(&ctx.app_state.db_pool)
        .await
        {
            Ok(Some(original_path)) => {
                tracing::debug!(cloud_url = %video_path_input, original_path = %original_path, "view_video: resolved cloud URL to local path");
                original_path
            }
            Ok(None) => {
                return format!("❌ Error: Cloud URL not found in database: {}. Try using get_output_videos to find the correct file.", video_path_input);
            }
            Err(e) => {
                return format!("❌ Error: Database lookup failed: {}", e);
            }
        }
    } else if tokio::fs::metadata(video_path_input).await.is_ok() {
        video_path_input.to_string()
    } else if tokio::fs::metadata(format!("uploads/{}", video_path_input))
        .await
        .is_ok()
    {
        format!("uploads/{}", video_path_input)
    } else {
        return format!(
            "❌ Error: Video file not found: {}. Tried both '{}' and 'uploads/{}'",
            video_path_input, video_path_input, video_path_input
        );
    };

    // Retrieve video analysis from Qdrant
    match crate::services::VideoVectorizationService::retrieve_video_analysis(
        &video_path,
        &ctx.app_state,
    )
    .await
    {
        Ok(analysis) => {
            // Format the analysis for LLM consumption
            let summary = analysis
                .get("video_summary")
                .and_then(|v| v.as_str())
                .unwrap_or("No summary");
            let duration = analysis
                .get("duration_seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let frame_count = analysis
                .get("frame_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            let mut result = format!("📹 **Video Analysis: {}**\n\n", video_path);
            result.push_str(&format!("**Duration:** {:.1}s\n", duration));
            result.push_str(&format!("**Frames Analyzed:** {}\n\n", frame_count));
            result.push_str(&format!("**Summary:**\n{}\n\n", summary));

            // Add frame details
            if let Some(frames) = analysis.get("frames").and_then(|v| v.as_array()) {
                result.push_str("**Frame-by-Frame Analysis:**\n");
                for (i, frame) in frames.iter().take(10).enumerate() {
                    let frame_num = frame
                        .get("frame_number")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(i as u64);
                    let timestamp = frame
                        .get("timestamp")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let desc = frame
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");

                    result.push_str(&format!(
                        "Frame {} ({:.1}s): {}\n",
                        frame_num, timestamp, desc
                    ));
                }
                if frames.len() > 10 {
                    result.push_str(&format!("\n... and {} more frames\n", frames.len() - 10));
                }
            }

            result
        }
        Err(e) => {
            format!("❌ Failed to retrieve video analysis: {}. Note: Video may not be vectorized yet. Try re-analyzing or waiting for vectorization to complete.", e)
        }
    }
}

/// View video placeholder - calls context version
async fn execute_view_video_claude(_args: &Value) -> String {
    format!("❌ Internal error: view_video must be called with context")
}

/// View video by retrieving vectorized embeddings - WITH AppState (Gemini version)
async fn execute_view_video_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let video_path_input = args
        .get("video_path")
        .and_then(|v| v.as_str())
        .or_else(|| args.get("video_path_or_url").and_then(|v| v.as_str()))
        .unwrap_or("");

    if video_path_input.is_empty() {
        return "❌ Error: video_path is required".to_string();
    }

    // Resolve file path - cloud URL → lookup original local path, else try local paths
    let video_path = if video_path_input.starts_with("http://")
        || video_path_input.starts_with("https://")
    {
        match sqlx::query_scalar::<_, String>(
            "SELECT file_path FROM output_videos WHERE r2_url = $1 LIMIT 1",
        )
        .bind(video_path_input)
        .fetch_optional(&ctx.app_state.db_pool)
        .await
        {
            Ok(Some(original_path)) => {
                tracing::debug!(cloud_url = %video_path_input, original_path = %original_path, "view_video (Gemini): resolved cloud URL");
                original_path
            }
            Ok(None) => {
                return format!("❌ Error: Cloud URL not found in database: {}. Try using get_output_videos to find the correct file.", video_path_input);
            }
            Err(e) => {
                return format!("❌ Error: Database lookup failed: {}", e);
            }
        }
    } else if tokio::fs::metadata(video_path_input).await.is_ok() {
        video_path_input.to_string()
    } else if tokio::fs::metadata(format!("uploads/{}", video_path_input))
        .await
        .is_ok()
    {
        format!("uploads/{}", video_path_input)
    } else {
        return format!(
            "❌ Error: Video file not found: {}. Tried both '{}' and 'uploads/{}'",
            video_path_input, video_path_input, video_path_input
        );
    };

    // Retrieve video analysis from Qdrant
    match crate::services::VideoVectorizationService::retrieve_video_analysis(
        &video_path,
        &ctx.app_state,
    )
    .await
    {
        Ok(analysis) => {
            // Format the analysis for LLM consumption
            let summary = analysis
                .get("video_summary")
                .and_then(|v| v.as_str())
                .unwrap_or("No summary");
            let duration = analysis
                .get("duration_seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let frame_count = analysis
                .get("frame_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            let mut result = format!("📹 **Video Analysis: {}**\n\n", video_path);
            result.push_str(&format!("**Duration:** {:.1}s\n", duration));
            result.push_str(&format!("**Frames Analyzed:** {}\n\n", frame_count));
            result.push_str(&format!("**Summary:**\n{}\n\n", summary));

            // Add frame details
            if let Some(frames) = analysis.get("frames").and_then(|v| v.as_array()) {
                result.push_str("**Frame-by-Frame Analysis:**\n");
                for (i, frame) in frames.iter().take(10).enumerate() {
                    let frame_num = frame
                        .get("frame_number")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(i as u64);
                    let timestamp = frame
                        .get("timestamp")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let desc = frame
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");

                    result.push_str(&format!(
                        "Frame {} ({:.1}s): {}\n",
                        frame_num, timestamp, desc
                    ));
                }
                if frames.len() > 10 {
                    result.push_str(&format!("\n... and {} more frames\n", frames.len() - 10));
                }
            }

            result
        }
        Err(e) => {
            format!("❌ Failed to retrieve video analysis: {}. Note: Video may not be vectorized yet. Try re-analyzing or waiting for vectorization to complete.", e)
        }
    }
}

/// View video placeholder - calls context version
async fn execute_view_video_gemini(_args: &HashMap<String, Value>) -> String {
    format!("❌ Internal error: view_video must be called with context")
}

/// Review video against original requirements - WITH AppState (Claude version).
/// Uses the 4-model fallback chain (NIM → Bedrock → Ollama/Gemma 4 → Gemini)
/// for full native video analysis via render_review, plus FFmpeg-based QA.
/// Build the narration timeline hint from the TTS artifact (Kokoro/Gemini/
/// ElevenLabs). The TTS already measured every line, so AV sync no longer
/// needs the unreachable VibeVoice transcription. The dense frame review
/// receives these lines and timestamps and checks the visuals against them.
async fn narration_timeline_hint(ctx: &ToolExecutionContext) -> Option<String> {
    let wid = ctx.workflow_id?;
    let content: Option<String> = sqlx::query_scalar::<_, String>(
        "SELECT content FROM workflow_artifacts \
         WHERE workflow_id = $1 AND stage LIKE 'narration%' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    let scenes: Vec<serde_json::Value> = serde_json::from_str(content.as_deref()?).ok()?;
    if scenes.is_empty() {
        return None;
    }
    let mut hint = String::from(
        "\n\nNARRATION TIMELINE (current TTS): verify the frames against these \
         exact line timestamps and flag any visual/narration mismatch.\n",
    );
    let mut has_text = false;
    for scene in scenes.iter().take(24) {
        let start = scene.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let duration = scene
            .get("duration")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let text = scene.get("text").and_then(|v| v.as_str()).unwrap_or("");
        if !text.trim().is_empty() {
            has_text = true;
        }
        hint.push_str(&format!(
            "- {:.1}s–{:.1}s: \"{}\"\n",
            start,
            start + duration,
            text.chars().take(160).collect::<String>()
        ));
    }
    if !has_text {
        return None;
    }
    Some(hint)
}

/// Record that the latest rendered composition failed QA. The render cache
/// checks this marker and refuses to return the same MP4 again, forcing the
/// agent to change the composition instead of looping on a cached render.
async fn mark_render_qa_failed(
    ctx: &ToolExecutionContext,
    score: i32,
    feedback: &str,
    hint: Option<&str>,
) {
    let Some(wid) = ctx.workflow_id else {
        return;
    };
    let stage: Option<String> = sqlx::query_scalar::<_, String>(
        "SELECT stage FROM workflow_artifacts \
         WHERE workflow_id = $1 AND stage LIKE 'render:%' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(wid)
    .fetch_optional(&ctx.app_state.db_pool)
    .await
    .ok()
    .flatten();
    let Some(stage) = stage else {
        return;
    };
    let Some(hash) = stage.strip_prefix("render:") else {
        return;
    };
    let reason: String = format!(
        "QA failed (score {score}/10): {feedback} {}",
        hint.unwrap_or("")
    )
    .chars()
    .take(1200)
    .collect();
    let _ = crate::services::workflow_artifact::WorkflowArtifact::save(
        &ctx.app_state.db_pool,
        wid,
        &format!("qa_fail:{hash}"),
        "qa_fail",
        Some(reason.as_str()),
        None,
        Some("local"),
        &serde_json::json!({"score": score, "pass": false}),
    )
    .await;
}

async fn execute_review_video_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let video_path_input = args["video_path"]
        .as_str()
        .or_else(|| args["video_path_or_url"].as_str())
        .unwrap_or("");
    let original_request = args["original_request"].as_str().unwrap_or("");
    let expected_features = args
        .get("expected_features")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();

    if video_path_input.is_empty() || original_request.is_empty() {
        return "❌ Error: video_path and original_request are required".to_string();
    }

    let app_state = &ctx.app_state;

    // Resolve file path - try cloud URL first (pass through to review_render),
    // then as-is, uploads/, outputs/ directories
    let video_path = if video_path_input.starts_with("http://")
        || video_path_input.starts_with("https://")
    {
        // Cloud URL — review_render handles download internally via download_to_temp
        video_path_input.to_string()
    } else if tokio::fs::metadata(video_path_input).await.is_ok() {
        video_path_input.to_string()
    } else if tokio::fs::metadata(format!("uploads/{}", video_path_input))
        .await
        .is_ok()
    {
        format!("uploads/{}", video_path_input)
    } else if tokio::fs::metadata(format!("outputs/{}", video_path_input))
        .await
        .is_ok()
    {
        format!("outputs/{}", video_path_input)
    } else {
        return format!(
            "❌ Error: Video file not found: {}. Tried cloud URL, 'uploads/', 'outputs/', and as-is",
            video_path_input
        );
    };

    if !video_path.starts_with("http") {
        if let Err(_) = tokio::fs::metadata(&video_path).await {
            return format!("❌ Error: Video file does not exist: {}", video_path);
        }
    }

    let mut review = String::new();

    // 1. Run FFmpeg-based QA on the full video
    if !video_path.starts_with("http") {
        review.push_str(&run_final_qa(&video_path));
    } else {
        review.push_str("⏭️ FFmpeg QA skipped (cloud URL — not available locally)\n");
    }
    review.push_str("\n");

    // 2. Use the 4-model fallback chain for LLM-based review
    let expected_hint = if !expected_features.is_empty() {
        format!(
            "\nEXPECTED FEATURES to verify: {}",
            expected_features.join(", ")
        )
    } else {
        String::new()
    };
    let narration_hint = narration_timeline_hint(ctx).await.unwrap_or_default();
    let qa_prompt = format!(
        "{}. Check if the video meets these requirements.\n\
         Rate 1-10, return JSON with 'score', 'feedback', and 'retry_hint'.{}{}",
        original_request, expected_hint, narration_hint
    );

    let mut llm_review = crate::render_review::review_render(
        app_state,
        &video_path,
        &qa_prompt,
        "review_video",
        None,
    )
    .await;

    let full_video_analysis = format!(
        "Dense frame review: {}",
        llm_review.feedback.chars().take(800).collect::<String>()
    );

    // Deterministic craft QA is authoritative. An unavailable LLM reviewer
    // (score 0 / pass true) must never ship a video with a static or empty hold.
    let craft_failed = (review.contains("Dead-frame check") && review.contains("❌ FAIL"))
        || review.contains("Craft QA failure");
    if craft_failed && llm_review.pass {
        llm_review.pass = false;
        llm_review.score = llm_review.score.min(3).max(1);
        if llm_review.retry_hint.is_none() {
            llm_review.retry_hint = Some(
                "Craft QA failed: re-render with continuous motion in every scene; \
                 remove any fully-static/empty hold longer than 2.5s and keep the \
                 end card at or under 2s."
                    .to_string(),
            );
        }
    }

    review.push_str(&format!("**LLM Review (4-model chain):**\n"));
    review.push_str(&format!("  • Score: {}/10\n", llm_review.score));
    review.push_str(&format!(
        "  • Verdict: {}\n",
        if llm_review.pass {
            "✅ PASS"
        } else {
            "⚠️ FAIL"
        }
    ));
    review.push_str(&format!("  • Feedback: {}\n", llm_review.feedback));
    if let Some(hint) = &llm_review.retry_hint {
        review.push_str(&format!("  • Retry Hint: {}\n", hint));
    }
    review.push_str("\n");

    // Check expected features via the LLM review's feedback text
    if !expected_features.is_empty() {
        review.push_str("**Expected Features Check:**\n");
        for feature in &expected_features {
            let feature_lower = feature.to_lowercase();
            let feedback_lower = llm_review.feedback.to_lowercase();
            let summary_lower = full_video_analysis.to_lowercase();
            let found =
                feedback_lower.contains(&feature_lower) || summary_lower.contains(&feature_lower);

            let status = if found { "✅" } else { "⚠️" };
            review.push_str(&format!("  {} {}\n", status, feature));
        }
        review.push_str("\n");
    }

    review.push_str(&format!(
        "**Full Video Analysis:**\n{}\n",
        full_video_analysis
    ));

    let mut sync_craft_fail = false;
    if narration_hint.is_empty() {
        // Legacy fallback only: current runs carry the TTS line timeline.
        let av_sync = crate::services::av_sync_qa::verify_av_sync(app_state, &video_path).await;
        review.push('\n');
        review.push_str(&av_sync.render_markdown());
        if let Some(sync_hint) = av_sync.retry_hint() {
            review.push_str(&format!("  • Sync Retry Hint: {sync_hint}\n"));
        }
        sync_craft_fail = av_sync.hard_fail();
    } else {
        review.push('\n');
        review.push_str("**AV-Sync Verification (TTS timeline):** ✅ line timings supplied to the dense frame review — VibeVoice not required.\n");
    }

    // Craft QA gates (Motionmaxxing-derived, owner-approved Nov 13 2026):
    // deterministic checks for dead frames (G2) and overlong end holds (G3).
    if let Ok(craft_path) = crate::services::av_sync_qa::resolve_video_for_craft(&video_path).await
    {
        let craft = crate::services::craft_qa::verify_craft(&craft_path).await;
        review.push('\n');
        review.push_str(&craft.render_markdown());
        if let Some(craft_hint) = craft.retry_hint() {
            review.push_str(&format!("  • Craft Retry Hint: {craft_hint}\n"));
        }
        sync_craft_fail |= craft.hard_fail();
    }

    let overall_pass = llm_review.pass && !sync_craft_fail;
    if !overall_pass {
        mark_render_qa_failed(
            ctx,
            llm_review.score,
            &llm_review.feedback,
            llm_review.retry_hint.as_deref(),
        )
        .await;
    }
    review.push_str(&format!(
        "\n**Review Result:** {}\n",
        if overall_pass {
            "✅ PASS"
        } else {
            "⚠️ FAIL"
        }
    ));

    review
}

/// Review video placeholder - calls context version
async fn execute_review_video_claude(_args: &Value) -> String {
    format!("❌ Internal error: review_video must be called with context")
}

/// Review video against original requirements - WITH AppState (Gemini/Agent version).
/// Uses the 4-model fallback chain for full native video analysis.
async fn execute_review_video_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let video_path_input = args
        .get("video_path")
        .and_then(|v| v.as_str())
        .or_else(|| args.get("video_path_or_url").and_then(|v| v.as_str()))
        .unwrap_or("");
    let original_request = args
        .get("original_request")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let expected_features = args
        .get("expected_features")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();

    if video_path_input.is_empty() || original_request.is_empty() {
        return "❌ Error: video_path and original_request are required".to_string();
    }

    let app_state = &ctx.app_state;

    let video_path = if video_path_input.starts_with("http://")
        || video_path_input.starts_with("https://")
    {
        // Cloud URL — review_render handles download internally via download_to_temp
        video_path_input.to_string()
    } else if tokio::fs::metadata(video_path_input).await.is_ok() {
        video_path_input.to_string()
    } else if tokio::fs::metadata(format!("uploads/{}", video_path_input))
        .await
        .is_ok()
    {
        format!("uploads/{}", video_path_input)
    } else if tokio::fs::metadata(format!("outputs/{}", video_path_input))
        .await
        .is_ok()
    {
        format!("outputs/{}", video_path_input)
    } else {
        return format!(
            "❌ Error: Video file not found: {}. Tried cloud URL, 'uploads/', 'outputs/', and as-is",
            video_path_input
        );
    };

    if !video_path.starts_with("http") {
        if let Err(_) = tokio::fs::metadata(&video_path).await {
            return format!("❌ Error: Video file does not exist: {}", video_path);
        }
    }

    let mut review = String::new();

    // 1. Run FFmpeg-based QA on the full video
    if !video_path.starts_with("http") {
        review.push_str(&run_final_qa(&video_path));
    } else {
        review.push_str("⏭️ FFmpeg QA skipped (cloud URL — not available locally)\n");
    }
    review.push_str("\n");

    // 2. Use the 4-model fallback chain for LLM-based review
    let expected_hint = if !expected_features.is_empty() {
        format!(
            "\nEXPECTED FEATURES to verify: {}",
            expected_features.join(", ")
        )
    } else {
        String::new()
    };
    let narration_hint = narration_timeline_hint(ctx).await.unwrap_or_default();
    let qa_prompt = format!(
        "{}. Check if the video meets these requirements.\n\
         Rate 1-10, return JSON with 'score', 'feedback', and 'retry_hint'.{}{}",
        original_request, expected_hint, narration_hint
    );

    let mut llm_review = crate::render_review::review_render(
        app_state,
        &video_path,
        &qa_prompt,
        "review_video",
        None,
    )
    .await;

    let full_video_analysis = format!(
        "Dense frame review: {}",
        llm_review.feedback.chars().take(800).collect::<String>()
    );

    // Deterministic craft QA is authoritative. An unavailable LLM reviewer
    // (score 0 / pass true) must never ship a video with a static or empty hold.
    let craft_failed = (review.contains("Dead-frame check") && review.contains("❌ FAIL"))
        || review.contains("Craft QA failure");
    if craft_failed && llm_review.pass {
        llm_review.pass = false;
        llm_review.score = llm_review.score.min(3).max(1);
        if llm_review.retry_hint.is_none() {
            llm_review.retry_hint = Some(
                "Craft QA failed: re-render with continuous motion in every scene; \
                 remove any fully-static/empty hold longer than 2.5s and keep the \
                 end card at or under 2s."
                    .to_string(),
            );
        }
    }

    review.push_str(&format!("**LLM Review (4-model chain):**\n"));
    review.push_str(&format!("  • Score: {}/10\n", llm_review.score));
    review.push_str(&format!(
        "  • Verdict: {}\n",
        if llm_review.pass {
            "✅ PASS"
        } else {
            "⚠️ FAIL"
        }
    ));
    review.push_str(&format!("  • Feedback: {}\n", llm_review.feedback));
    if let Some(hint) = &llm_review.retry_hint {
        review.push_str(&format!("  • Retry Hint: {}\n", hint));
    }
    review.push_str("\n");

    if !expected_features.is_empty() {
        review.push_str("**Expected Features Check:**\n");
        for feature in &expected_features {
            let feature_lower = feature.to_lowercase();
            let feedback_lower = llm_review.feedback.to_lowercase();
            let summary_lower = full_video_analysis.to_lowercase();
            let found =
                feedback_lower.contains(&feature_lower) || summary_lower.contains(&feature_lower);

            let status = if found { "✅" } else { "⚠️" };
            review.push_str(&format!("  {} {}\n", status, feature));
        }
        review.push_str("\n");
    }

    review.push_str(&format!(
        "**Full Video Analysis:**\n{}\n",
        full_video_analysis
    ));

    let mut sync_craft_fail = false;
    if narration_hint.is_empty() {
        // Legacy fallback only: current runs carry the TTS line timeline.
        let av_sync = crate::services::av_sync_qa::verify_av_sync(app_state, &video_path).await;
        review.push('\n');
        review.push_str(&av_sync.render_markdown());
        if let Some(sync_hint) = av_sync.retry_hint() {
            review.push_str(&format!("  • Sync Retry Hint: {sync_hint}\n"));
        }
        sync_craft_fail = av_sync.hard_fail();
    } else {
        review.push('\n');
        review.push_str("**AV-Sync Verification (TTS timeline):** ✅ line timings supplied to the dense frame review — VibeVoice not required.\n");
    }

    // Craft QA gates (Motionmaxxing-derived, owner-approved Nov 13 2026):
    // deterministic checks for dead frames (G2) and overlong end holds (G3).
    if let Ok(craft_path) = crate::services::av_sync_qa::resolve_video_for_craft(&video_path).await
    {
        let craft = crate::services::craft_qa::verify_craft(&craft_path).await;
        review.push('\n');
        review.push_str(&craft.render_markdown());
        if let Some(craft_hint) = craft.retry_hint() {
            review.push_str(&format!("  • Craft Retry Hint: {craft_hint}\n"));
        }
        sync_craft_fail |= craft.hard_fail();
    }

    let overall_pass = llm_review.pass && !sync_craft_fail;
    if !overall_pass {
        mark_render_qa_failed(
            ctx,
            llm_review.score,
            &llm_review.feedback,
            llm_review.retry_hint.as_deref(),
        )
        .await;
    }
    review.push_str(&format!(
        "\n**Review Result:** {}\n",
        if overall_pass {
            "✅ PASS"
        } else {
            "⚠️ FAIL"
        }
    ));

    review
}

/// Review video placeholder - calls context version
async fn execute_review_video_gemini(_args: &HashMap<String, Value>) -> String {
    format!("❌ Internal error: review_video must be called with context")
}

// ============================================================================
// IMAGE VIEWING TOOLS
// ============================================================================

/// View image placeholder - calls context version
async fn execute_view_image_claude(_args: &Value) -> String {
    format!("❌ Internal error: view_image must be called with context")
}

/// View image placeholder - calls context version
async fn execute_view_image_gemini(_args: &HashMap<String, Value>) -> String {
    format!("❌ Internal error: view_image must be called with context")
}

/// View/analyze an image using Gemini's vision capabilities - WITH AppState (Claude version)
async fn execute_view_image_with_state_claude(args: &Value, ctx: &ToolExecutionContext) -> String {
    let image_path_input = args["image_path"].as_str().unwrap_or("");

    if image_path_input.is_empty() {
        return "❌ Error: image_path is required".to_string();
    }

    // Read image bytes — from local file or download cloud URL
    let image_bytes =
        if image_path_input.starts_with("http://") || image_path_input.starts_with("https://") {
            match reqwest::get(image_path_input).await {
                Ok(resp) => resp.bytes().await.unwrap_or_default().to_vec(),
                Err(e) => return format!("❌ Error: Failed to download image from URL: {}", e),
            }
        } else {
            // Resolve local file path — try as-is first, then try outputs/
            let local_path = if tokio::fs::metadata(image_path_input).await.is_ok() {
                image_path_input.to_string()
            } else if tokio::fs::metadata(format!("outputs/{}", image_path_input))
                .await
                .is_ok()
            {
                format!("outputs/{}", image_path_input)
            } else {
                return format!(
                    "❌ Error: Image file not found: {}. Tried both '{}' and 'outputs/{}'",
                    image_path_input, image_path_input, image_path_input
                );
            };
            match tokio::fs::read(&local_path).await {
                Ok(bytes) => bytes,
                Err(e) => return format!("❌ Failed to read image file: {}", e),
            }
        };

    if image_bytes.is_empty() {
        return "❌ Error: Downloaded or read image is empty".to_string();
    }

    // Use Gemini (or NIM vision fallback) to analyze the image
    let analysis = analyze_image_gemini_nim_fallback(
        &image_bytes,
        "Analyze this image in detail. Describe what you see, colors, composition, style, text if any, and whether it would work well as a video overlay or background.",
        ctx.app_state.nvidia_nim_vision_client.as_ref(),
    ).await;
    format!(
        "🖼️ **Image Analysis: {}**\n\n{}",
        image_path_input, analysis
    )
}

/// View/analyze an image using Gemini (or NIM vision) capabilities - WITH AppState (Gemini version)
async fn execute_view_image_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let image_path_input = args
        .get("image_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if image_path_input.is_empty() {
        return "❌ Error: image_path is required".to_string();
    }

    // Read image bytes — from local file or download cloud URL
    let image_bytes =
        if image_path_input.starts_with("http://") || image_path_input.starts_with("https://") {
            match reqwest::get(image_path_input).await {
                Ok(resp) => resp.bytes().await.unwrap_or_default().to_vec(),
                Err(e) => return format!("❌ Error: Failed to download image from URL: {}", e),
            }
        } else {
            let local_path = if tokio::fs::metadata(image_path_input).await.is_ok() {
                image_path_input.to_string()
            } else if tokio::fs::metadata(format!("outputs/{}", image_path_input))
                .await
                .is_ok()
            {
                format!("outputs/{}", image_path_input)
            } else {
                return format!(
                    "❌ Error: Image file not found: {}. Tried both '{}' and 'outputs/{}'",
                    image_path_input, image_path_input, image_path_input
                );
            };
            match tokio::fs::read(&local_path).await {
                Ok(bytes) => bytes,
                Err(e) => return format!("❌ Failed to read image file: {}", e),
            }
        };

    if image_bytes.is_empty() {
        return "❌ Error: Downloaded or read image is empty".to_string();
    }

    let analysis = analyze_image_gemini_nim_fallback(
        &image_bytes,
        "Analyze this image in detail. Describe what you see, colors, composition, style, text if any, and whether it would work well as a video overlay or background.",
        ctx.app_state.nvidia_nim_vision_client.as_ref(),
    ).await;
    format!(
        "🖼️ **Image Analysis: {}**\n\n{}",
        image_path_input, analysis
    )
}

// ============================================================================
// ELEVEN LABS AUDIO GENERATION TOOLS
// ============================================================================

/// Placeholder functions for tools that need context
async fn execute_generate_text_to_speech_placeholder_claude(_args: &Value) -> String {
    "❌ Internal error: generate_text_to_speech must be called with context".to_string()
}

async fn execute_generate_text_to_speech_placeholder_gemini(
    _args: &HashMap<String, Value>,
) -> String {
    "❌ Internal error: generate_text_to_speech must be called with context".to_string()
}

async fn execute_generate_sound_effect_placeholder_claude(_args: &Value) -> String {
    "❌ Internal error: generate_sound_effect must be called with context".to_string()
}

async fn execute_generate_sound_effect_placeholder_gemini(
    _args: &HashMap<String, Value>,
) -> String {
    "❌ Internal error: generate_sound_effect must be called with context".to_string()
}

async fn execute_generate_music_placeholder_claude(_args: &Value) -> String {
    "❌ Internal error: generate_music must be called with context".to_string()
}

async fn execute_generate_music_placeholder_gemini(_args: &HashMap<String, Value>) -> String {
    "❌ Internal error: generate_music must be called with context".to_string()
}

async fn execute_add_voiceover_placeholder_claude(_args: &Value) -> String {
    "❌ Internal error: add_voiceover_to_video must be called with context".to_string()
}

async fn execute_add_voiceover_placeholder_gemini(_args: &HashMap<String, Value>) -> String {
    "❌ Internal error: add_voiceover_to_video must be called with context".to_string()
}

async fn execute_transcribe_audio_url_placeholder_claude(_args: &Value) -> String {
    "❌ Internal error: transcribe_audio_url must be called with context".to_string()
}

async fn execute_transcribe_audio_url_placeholder_gemini(_args: &HashMap<String, Value>) -> String {
    "❌ Internal error: transcribe_audio_url must be called with context".to_string()
}

fn format_transcription_result(payload: &Value) -> String {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let model = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let text = payload
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let segment_count = payload
        .get("segments")
        .and_then(|v| v.as_array())
        .map(|segments| segments.len())
        .unwrap_or(0);

    if text.is_empty() {
        format!(
            "✅ Transcription completed using {} ({}) but returned no transcript text.",
            provider, model
        )
    } else {
        format!(
            "✅ Transcription completed using {} ({}).\nTranscript:\n{}\n\nSegments: {}",
            provider, model, text, segment_count
        )
    }
}

/// Measure the real duration of an audio file with ffprobe.
async fn probe_audio_duration_secs(path: &str) -> Result<f64, String> {
    let output = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nokey=1:noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .await
        .map_err(|e| format!("ffprobe spawn failed: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    raw.trim()
        .parse::<f64>()
        .map_err(|e| format!("ffprobe duration parse failed ({raw:?}): {e}"))
}

async fn cleanup_narration_temps(paths: &[String]) {
    for path in paths {
        let _ = tokio::fs::remove_file(path).await;
    }
}

/// Deterministic narration planner for multi-scene videos.
///
/// Synthesizes every scene line separately, measures the real speech duration,
/// pads it with the requested gap, concatenates the result into one audio file,
/// and returns an exact scene timeline. The agent uses those timings for the
/// HyperFrames `data-start` / `data-duration` attributes, so scene changes can
/// never outrun the narration.
/// Synthesize one narration line with the full provider chain.
///
/// `generate_narration` used to be VibeVoice-only: when the CPU worker queued
/// out it burned 3 attempts × 240 s per line and then aborted the whole
/// storyboard. Now it falls through to the keyless provider, and when
/// `KEYLESS_TTS_FIRST=1` it skips the slow microservice entirely.
async fn synthesize_narration_line(
    kokoro: Option<&crate::kokoro_client::KokoroClient>,
    gemini_api_key: Option<&str>,
    vibevoice: Option<&crate::vibevoice_client::VibeVoiceClient>,
    line: &str,
    voice: &str,
    metadata: &Value,
    keyless_lang: &str,
    keyless_first: bool,
) -> Result<Vec<u8>, String> {
    let mut last_error = String::new();

    // Provider order: Kokoro -> Gemini 2.5 Flash TTS -> VibeVoice -> keyless.
    // The legacy KEYLESS_TTS_FIRST override only applies when neither of the
    // two preferred providers is configured.
    let keyless_first = keyless_first && kokoro.is_none() && gemini_api_key.is_none();

    if let Some(client) = kokoro {
        let started = std::time::Instant::now();
        match client.synthesize(line, voice, 1.0).await {
            Ok(bytes) if bytes.len() >= 1_000 => {
                tracing::info!(
                    "🎙️ narration provider=kokoro bytes={} ms={}",
                    bytes.len(),
                    started.elapsed().as_millis()
                );
                return Ok(bytes);
            }
            Ok(bytes) => {
                last_error = format!("Kokoro returned only {} bytes", bytes.len());
                tracing::warn!(
                    "Kokoro produced only {} bytes after {}ms",
                    bytes.len(),
                    started.elapsed().as_millis()
                );
            }
            Err(e) => {
                last_error = format!("Kokoro: {e}");
                tracing::warn!(
                    "Kokoro failed after {}ms: {e}",
                    started.elapsed().as_millis()
                );
            }
        }
    }

    if let Some(api_key) = gemini_api_key {
        let started = std::time::Instant::now();
        match crate::gemini_tts::synthesize(api_key, line, voice).await {
            Ok(bytes) if bytes.len() >= 1_000 => {
                tracing::info!(
                    "🎙️ narration provider=gemini bytes={} ms={}",
                    bytes.len(),
                    started.elapsed().as_millis()
                );
                return Ok(bytes);
            }
            Ok(bytes) => {
                last_error = format!("{last_error}; Gemini TTS only {} bytes", bytes.len())
            }
            Err(e) => last_error = format!("{last_error}; Gemini TTS: {e}"),
        }
    }

    if keyless_first {
        let started = std::time::Instant::now();
        match crate::keyless_tts::synthesize(line, keyless_lang).await {
            Ok(bytes) if bytes.len() >= 1_000 => {
                tracing::info!(
                    "🎙️ narration provider=keyless bytes={} ms={}",
                    bytes.len(),
                    started.elapsed().as_millis()
                );
                return Ok(bytes);
            }
            Ok(bytes) => last_error = format!("keyless TTS returned only {} bytes", bytes.len()),
            Err(e) => last_error = format!("keyless TTS: {e}"),
        }
    }

    if let Some(client) = vibevoice {
        for attempt in 0..3 {
            let started = std::time::Instant::now();
            match client
                .text_to_speech_base64(line, voice, "mp3", None, Some(metadata.clone()))
                .await
            {
                Ok(bytes) if bytes.len() >= 1_000 => {
                    tracing::info!(
                        "🎙️ narration provider=vibevoice bytes={} ms={}",
                        bytes.len(),
                        started.elapsed().as_millis()
                    );
                    return Ok(bytes);
                }
                Ok(bytes) => last_error = format!("only {} bytes of audio", bytes.len()),
                Err(e) => last_error = e.to_string(),
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(5 * (attempt as u64 + 1))).await;
            }
        }
    }

    if !keyless_first && crate::keyless_tts::enabled() {
        let started = std::time::Instant::now();
        match crate::keyless_tts::synthesize(line, keyless_lang).await {
            Ok(bytes) if bytes.len() >= 1_000 => {
                tracing::info!(
                    "🎙️ narration provider=keyless bytes={} ms={}",
                    bytes.len(),
                    started.elapsed().as_millis()
                );
                return Ok(bytes);
            }
            Ok(bytes) => {
                last_error = format!("{last_error}; keyless TTS only {} bytes", bytes.len())
            }
            Err(e) => last_error = format!("{last_error}; keyless TTS: {e}"),
        }
    }

    Err(if last_error.is_empty() {
        "no TTS provider available".to_string()
    } else {
        last_error
    })
}

async fn execute_generate_narration_with_state(args: &Value, ctx: &ToolExecutionContext) -> String {
    // NOTE: an earlier duplicate of this cache block ran BEFORE argument
    // parsing and used `storage_url.unwrap_or_default()`. If an artifact row
    // existed with a NULL url it returned "Audio file: " (empty), poisoning
    // the retry. The single correct cache check lives below, after the lines
    // have been parsed and the content hash is known.

    // NIM providers sometimes serialize the array as a string or use
    // {text: ...} objects. Accept all three shapes so one bad-shaped call does
    // not force the agent into a slow per-line TTS fallback.
    let raw_lines = args
        .get("lines")
        .or_else(|| args.get("line"))
        .or_else(|| args.get("script"));
    let lines: Vec<String> = match raw_lines {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Object(o) => o
                    .get("text")
                    .or_else(|| o.get("line"))
                    .or_else(|| o.get("narration"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split('\n')
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect(),
        _ => Vec::new(),
    };

    if lines.is_empty() {
        return "❌ Error: lines must contain at least one non-empty narration line (array of strings, array of {text}, or newline-separated string)".to_string();
    }
    if lines.len() > 12 {
        return "❌ Error: at most 12 narration lines are supported per video".to_string();
    }

    // ── ARTIFACT IDEMPOTENCY (Nov 23 2026, hardened) ──
    // Key by a hash of the actual narration lines, not just the workflow id:
    // a targeted repair that rewrites the script must get fresh TTS instead of
    // reusing audio for the old words. Identical retries still hit the cache.
    let cache_voice = args.get("voice").and_then(|v| v.as_str()).unwrap_or("Emma");
    let cache_gap = args
        .get("gap_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.35);
    let narration_stage = format!(
        "narration:{}",
        short_hash(&format!("{:?}|{cache_voice}|{cache_gap:.2}", lines))
    );
    let force_regen = args
        .get("force_regenerate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !force_regen {
        if let Some(wid) = ctx.workflow_id {
            if let Some((content, url, meta)) =
                crate::services::workflow_artifact::WorkflowArtifact::load(
                    &ctx.app_state.db_pool,
                    wid,
                    &narration_stage,
                )
                .await
            {
                if let (Some(timeline), Some(audio_url)) = (content.as_deref(), url.as_deref()) {
                    if !audio_url.is_empty() && presigned_url_alive(audio_url) {
                        tracing::info!(workflow_id = %wid, stage = %narration_stage, "♻️ Reusing existing narration artifact");
                        return format!(
                            "♻️ Reusing existing narration (attempt 1 produced this) — skip TTS, proceed to next step.\n\
                             Audio URL: {}\n\
                             Duration: {}s\n\
                             SCENE_TIMELINE_JSON:\n{}\n\n\
                             ⛔ THIS AUDIO FILE IS NOT THE DELIVERABLE. DO NOT STOP HERE.\n\
                             NEXT REQUIRED ACTION: call hyperframes_render with an HTML composition built from SCENE_TIMELINE_JSON, \
                             then add_audio, then review_video, then submit_final_answer with the .mp4.",
                            audio_url,
                            meta.get("duration_seconds").and_then(|v| v.as_f64()).unwrap_or(0.0),
                            timeline
                        );
                    }
                    tracing::warn!(workflow_id = %wid, "cached narration URL is empty/expired — regenerating");
                }
            }
        }
    }

    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("outputs/narration.mp3");
    let output_file = ensure_outputs_directory(output_raw);
    let voice_raw = args
        .get("voice")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Emma");
    let voice = crate::agent::tool_executor::normalize_vibevoice_speaker(voice_raw);
    let gap = args
        .get("gap_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.35)
        .clamp(0.0, 2.0);

    let keyless_lang = crate::keyless_tts::lang_for_voice(&voice);
    let keyless_first = crate::keyless_tts::first() && crate::keyless_tts::enabled();
    let gemini_api_key = std::env::var("GEMINI_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
    if ctx.app_state.kokoro_client.is_none()
        && gemini_api_key.is_none()
        && ctx.app_state.vibevoice_client.is_none()
        && !crate::keyless_tts::enabled()
    {
        return "❌ generate_narration needs a TTS provider (Kokoro, GEMINI_API_KEY, VIBEVOICE_SERVICE_URL, or keyless TTS)"
            .to_string();
    }

    let run_id = uuid::Uuid::new_v4();
    let mut temp_paths: Vec<String> = Vec::new();
    let mut speech_durations: Vec<f64> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let metadata = serde_json::json!({
            "pipeline": "videosync-rust",
            "tool": "generate_narration",
            "line": idx,
        });
        // The persistent TTS service can be briefly saturated when several
        // sample packs render at once, and its CPU worker can sit in queue for
        // minutes. The chain therefore ends in the keyless provider instead of
        // aborting the whole storyboard.
        let bytes = match synthesize_narration_line(
            ctx.app_state.kokoro_client.as_ref(),
            gemini_api_key.as_deref(),
            ctx.app_state.vibevoice_client.as_ref(),
            line,
            &voice,
            &metadata,
            &keyless_lang,
            keyless_first,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(e) => {
                cleanup_narration_temps(&temp_paths).await;
                return format!("❌ Narration line {} failed: {}", idx + 1, e);
            }
        };

        let path = format!("outputs/narration_{run_id}_{idx}.mp3");
        if let Err(e) = tokio::fs::write(&path, &bytes).await {
            cleanup_narration_temps(&temp_paths).await;
            return format!("❌ Failed to save narration line {}: {e}", idx + 1);
        }
        let duration = match probe_audio_duration_secs(&path).await {
            Ok(d) => d,
            Err(e) => {
                temp_paths.push(path);
                cleanup_narration_temps(&temp_paths).await;
                return format!("❌ Could not measure narration line {}: {e}", idx + 1);
            }
        };
        if duration <= 0.05 {
            temp_paths.push(path);
            cleanup_narration_temps(&temp_paths).await;
            return format!("❌ Narration line {} produced empty audio", idx + 1);
        }

        temp_paths.push(path);
        speech_durations.push(duration);
    }

    // Every scene holds its line plus the gap before the next scene. The last
    // scene gets a short tail so the final frame does not cut on a hard stop.
    let scene_durations: Vec<f64> = speech_durations
        .iter()
        .enumerate()
        .map(|(idx, duration)| {
            let tail = if idx + 1 == speech_durations.len() {
                0.25
            } else {
                gap
            };
            ((duration + tail) * 1000.0).round() / 1000.0
        })
        .collect();
    let total: f64 = scene_durations.iter().sum();

    let mut command = StdCommand::new("ffmpeg");
    command.arg("-y");
    for path in &temp_paths {
        command.arg("-i").arg(path);
    }
    let mut filters: Vec<String> = Vec::new();
    for (idx, duration) in scene_durations.iter().enumerate() {
        filters.push(format!(
            "[{idx}:a]aresample=44100,aformat=sample_fmts=fltp:channel_layouts=mono,apad=whole_dur={duration:.3}[a{idx}]"
        ));
    }
    let labels: String = (0..temp_paths.len()).map(|i| format!("[a{i}]")).collect();
    filters.push(format!(
        "{labels}concat=n={}:v=0:a=1[out]",
        temp_paths.len()
    ));
    command
        .arg("-filter_complex")
        .arg(filters.join(";"))
        .arg("-map")
        .arg("[out]")
        .arg("-c:a")
        .arg("libmp3lame")
        .arg("-q:a")
        .arg("2")
        .arg(&output_file);

    let concat_result = command.output();
    cleanup_narration_temps(&temp_paths).await;

    let concat_output = match concat_result {
        Ok(output) => output,
        Err(e) => return format!("❌ Narration concat failed to start: {e}"),
    };
    if !concat_output.status.success() {
        return format!(
            "❌ Narration concat failed: {}",
            String::from_utf8_lossy(&concat_output.stderr)
                .chars()
                .take(800)
                .collect::<String>()
        );
    }

    let actual_total = probe_audio_duration_secs(&output_file)
        .await
        .unwrap_or(total);

    let mut scenes = Vec::new();
    let mut start = 0.0_f64;
    let mut timing_snippet = String::new();
    for (idx, duration) in scene_durations.iter().enumerate() {
        scenes.push(serde_json::json!({
            "index": idx + 1,
            "scene_id": format!("s{}", idx + 1),
            "start": ((start * 1000.0).round() / 1000.0),
            "duration": duration,
            "end": (((start + duration) * 1000.0).round() / 1000.0),
            "text": lines[idx].clone(),
            "words": lines[idx].split_whitespace().count(),
        }));
        timing_snippet.push_str(&format!(
            "  <div class=\"scene clip\" id=\"s{}\" data-start=\"{start:.3}\" data-duration=\"{duration:.3}\" data-track-index=\"0\">\n",
            idx + 1
        ));
        start += duration;
    }

    // ── SAVE ARTIFACT (tool does the saving, not the LLM) ──
    // Upload narration to cloud first so the URL is durable (not a local /tmp path).
    let cloud_url = crate::cloud_storage::upload_local_file_to_cloud(
        &output_file,
        "audio/mpeg",
        ctx.user_id.unwrap_or(0),
        &ctx.session_id,
        ctx.workflow_id,
        &ctx.app_state,
    )
    .await
    .ok();
    if let Some(wid) = ctx.workflow_id {
        if let Some(ref durable_url) = cloud_url {
            crate::services::workflow_artifact::WorkflowArtifact::save(
                &ctx.app_state.db_pool,
                wid,
                &narration_stage,
                "audio_url",
                Some(&serde_json::to_string_pretty(&scenes).unwrap_or_else(|_| "[]".to_string())),
                Some(durable_url),
                Some("cloud"),
                &serde_json::json!({ "duration_seconds": actual_total, "scene_count": scenes.len(), "voice": voice }),
            ).await;
            tracing::info!(workflow_id = %wid, stage = %narration_stage, "💾 Saved narration artifact to DB");
        } else {
            // NEVER cache a local-only path as a durable artifact: a requeued
            // run may land on a different worker where /tmp and outputs/ are
            // empty, and the retry would reuse a nonexistent file forever.
            tracing::warn!(workflow_id = %wid, "cloud upload failed — NOT caching local narration path as artifact");
        }
    }

    format!(
        "⛔ STOP — THIS AUDIO FILE IS NOT THE DELIVERABLE. DO NOT STOP HERE. DO NOT CALL submit_final_answer.\n\
         NEXT REQUIRED ACTION (mandatory, do not skip): build the HyperFrames HTML scenes from SCENE_TIMELINE_JSON below and call \
         hyperframes_render (root data-duration=\"{actual_total:.3}\"), then \
         add_audio(input_file=<render.mp4>, audio_file=\"{output_file}\", output_file=<final_video>.mp4), \
         then review_video, then submit_final_answer with the .mp4. \
         Publishing an audio-only file fails with ARTIFACT_INVALID: NO video stream.\n\n\
         ✅ Narration ready: {output_file}\n\
         Total audio: {actual_total:.3}s across {} scenes (gap {gap:.2}s)\n\n\
         SCENE_TIMELINE_JSON:\n{}\n\n\
         HYPERFRAMES_TIMING (copy exactly; root data-duration=\"{actual_total:.3}\"):\n{}\n\
         RULES: scenes tile end-to-end; no gaps/overlaps; last element enters by 50% of scene; no fade-to-black mid-sentence; text fits frame (8-10% margins, clamp fonts).",
        serde_json::to_string_pretty(&scenes).unwrap_or_else(|_| "[]".to_string()),
        timing_snippet,
        actual_total = actual_total,
        gap = gap,
    )
}

/// Fourth TTS provider: keyless HTTP endpoint (Google Translate).
///
/// Returns `Some("✅ ...")` when audio was written, `None` when disabled or the
/// fallback failed (callers then keep whatever error the paid providers gave).
async fn try_keyless_tts(text: &str, output_file: &str, voice: &str) -> Option<String> {
    if !crate::keyless_tts::enabled() {
        return None;
    }
    let output_file = ensure_outputs_directory(output_file);
    if output_file.is_empty() {
        return None;
    }
    let lang = crate::keyless_tts::lang_for_voice(voice);
    match crate::keyless_tts::synthesize(text, &lang).await {
        Ok(bytes) if !bytes.is_empty() => match tokio::fs::write(&output_file, &bytes).await {
            Ok(_) => {
                tracing::info!(
                    "🎙️ keyless TTS (lang={}) wrote {} bytes → {}",
                    lang,
                    bytes.len(),
                    output_file
                );
                Some(format!(
                    "✅ Generated speech using keyless TTS ({lang}) and saved to: {output_file}"
                ))
            }
            Err(e) => {
                tracing::warn!("keyless TTS: cannot write {output_file}: {e}");
                None
            }
        },
        Ok(_) => None,
        Err(e) => {
            tracing::warn!("keyless TTS failed: {e}");
            None
        }
    }
}

/// Generate text-to-speech using Eleven Labs (Claude version)
async fn execute_generate_text_to_speech_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let text = args["text"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");
    let voice = args
        .get("voice")
        .and_then(|v| v.as_str())
        .unwrap_or("Rachel");
    let model = args.get("model").and_then(|v| v.as_str());

    if text.is_empty() || output_file.is_empty() {
        return "❌ Error: text and output_file are required".to_string();
    }

    tracing::info!(
        "🎙️ generate_text_to_speech: Starting TTS generation - Voice: {}, Text length: {} chars",
        voice,
        text.len()
    );

    // Try Eleven Labs first if available
    if let Some(ref elevenlabs_client) = ctx.app_state.elevenlabs_client {
        tracing::info!("🎙️ generate_text_to_speech: Using ElevenLabs API");
        let voice_id = crate::elevenlabs_client::DefaultVoices::get_voice_id_by_name(voice)
            .unwrap_or(crate::elevenlabs_client::DefaultVoices::RACHEL);

        let model_id = model.or(Some("eleven_flash_v2_5"));

        match elevenlabs_client
            .text_to_speech(text, voice_id, model_id, None, Some("mp3_44100_128"))
            .await
        {
            Ok(audio_bytes) => match tokio::fs::write(&output_file, &audio_bytes).await {
                Ok(_) => {
                    return format!(
                        "✅ Generated speech using Eleven Labs ({}) and saved to: {}",
                        voice, output_file
                    )
                }
                Err(e) => return format!("❌ Failed to save audio file: {}", e),
            },
            Err(e) => {
                tracing::warn!("Eleven Labs TTS failed, falling back to Gemini: {}", e);
            }
        }
    }

    // Fourth provider, opt-in first position: the VibeVoice CPU worker can sit
    // in its queue for minutes before timing out, so a healthy keyless path is
    // worth trying before burning the render budget on it.
    if crate::keyless_tts::first() {
        if let Some(msg) = try_keyless_tts(text, &*output_file, voice).await {
            return msg;
        }
    }

    if let Some(ref vibevoice_client) = ctx.app_state.vibevoice_client {
        tracing::info!("🎤 generate_text_to_speech: Trying VibeVoice microservice");
        let metadata = serde_json::json!({
            "pipeline": "videosync-rust",
            "tool": "generate_text_to_speech",
            "provider_order": "elevenlabs_then_vibevoice_then_gemini",
        });
        match vibevoice_client
            .text_to_speech_base64(
                text,
                &normalize_vibevoice_speaker(voice),
                "mp3",
                None,
                Some(metadata),
            )
            .await
        {
            Ok(audio_bytes) => match tokio::fs::write(&output_file, &audio_bytes).await {
                Ok(_) => {
                    return format!(
                        "✅ Generated speech using VibeVoice ({}) and saved to: {}",
                        voice, output_file
                    )
                }
                Err(e) => return format!("❌ Failed to save audio file: {}", e),
            },
            Err(e) => {
                tracing::warn!("VibeVoice TTS failed, falling back to Gemini: {}", e);
            }
        }
    }

    // Last resort: Gemini-class provider, then the keyless HTTP fallback.
    let result = execute_generate_text_to_speech_claude(args).await;
    if !result.starts_with('❌') && !result.starts_with("Error") {
        return result;
    }
    if let Some(msg) = try_keyless_tts(text, output_file, voice).await {
        return msg;
    }
    result
}

/// Generate text-to-speech using Eleven Labs (Gemini version)
async fn execute_generate_text_to_speech_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let voice = args
        .get("voice")
        .and_then(|v| v.as_str())
        .unwrap_or("Rachel");
    let model = args.get("model").and_then(|v| v.as_str());

    if text.is_empty() || output_file.is_empty() {
        return "❌ Error: text and output_file are required".to_string();
    }

    tracing::info!(
        "🎙️ generate_text_to_speech: Starting TTS generation - Voice: {}, Text length: {} chars",
        voice,
        text.len()
    );

    // Try Eleven Labs first if available
    if let Some(ref elevenlabs_client) = ctx.app_state.elevenlabs_client {
        tracing::info!("🎙️ generate_text_to_speech: Using ElevenLabs API");
        let voice_id = crate::elevenlabs_client::DefaultVoices::get_voice_id_by_name(voice)
            .unwrap_or(crate::elevenlabs_client::DefaultVoices::RACHEL);

        let model_id = model.or(Some("eleven_flash_v2_5"));

        match elevenlabs_client
            .text_to_speech(text, voice_id, model_id, None, Some("mp3_44100_128"))
            .await
        {
            Ok(audio_bytes) => match tokio::fs::write(&output_file, &audio_bytes).await {
                Ok(_) => {
                    return format!(
                        "✅ Generated speech using Eleven Labs ({}) and saved to: {}",
                        voice, output_file
                    )
                }
                Err(e) => return format!("❌ Failed to save audio file: {}", e),
            },
            Err(e) => {
                tracing::warn!("Eleven Labs TTS failed, falling back to Gemini: {}", e);
            }
        }
    }

    // Fourth provider, opt-in first position: the VibeVoice CPU worker can sit
    // in its queue for minutes before timing out, so a healthy keyless path is
    // worth trying before burning the render budget on it.
    if crate::keyless_tts::first() {
        if let Some(msg) = try_keyless_tts(text, &*output_file, voice).await {
            return msg;
        }
    }

    if let Some(ref vibevoice_client) = ctx.app_state.vibevoice_client {
        tracing::info!("🎤 generate_text_to_speech: Trying VibeVoice microservice");
        let metadata = serde_json::json!({
            "pipeline": "videosync-rust",
            "tool": "generate_text_to_speech",
            "provider_order": "elevenlabs_then_vibevoice_then_gemini",
        });
        match vibevoice_client
            .text_to_speech_base64(
                text,
                &normalize_vibevoice_speaker(voice),
                "mp3",
                None,
                Some(metadata),
            )
            .await
        {
            Ok(audio_bytes) => match tokio::fs::write(&output_file, &audio_bytes).await {
                Ok(_) => {
                    return format!(
                        "✅ Generated speech using VibeVoice ({}) and saved to: {}",
                        voice, output_file
                    )
                }
                Err(e) => return format!("❌ Failed to save audio file: {}", e),
            },
            Err(e) => {
                tracing::warn!("VibeVoice TTS failed, falling back to Gemini: {}", e);
            }
        }
    }

    // Last resort: Gemini-class provider, then the keyless HTTP fallback.
    let result = execute_generate_text_to_speech_gemini(args).await;
    if !result.starts_with('❌') && !result.starts_with("Error") {
        return result;
    }
    if let Some(msg) = try_keyless_tts(text, &output_file, voice).await {
        return msg;
    }
    result
}

/// Generate sound effect using Eleven Labs (Claude version)
async fn execute_generate_sound_effect_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let description = args["description"].as_str().unwrap_or("");
    let output_file_raw = args["output_file"].as_str().unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let duration = args.get("duration_seconds").and_then(|v| v.as_f64());
    let prompt_influence = args.get("prompt_influence").and_then(|v| v.as_f64());

    if description.is_empty() || output_file.is_empty() {
        return "❌ Error: description and output_file are required".to_string();
    }

    if let Some(ref elevenlabs_client) = ctx.app_state.elevenlabs_client {
        match elevenlabs_client
            .generate_sound_effect(description, duration, prompt_influence)
            .await
        {
            Ok(audio_bytes) => match tokio::fs::write(&output_file, &audio_bytes).await {
                Ok(_) => format!(
                    "✅ Generated sound effect using Eleven Labs and saved to: {}",
                    output_file
                ),
                Err(e) => format!("❌ Failed to save sound effect: {}", e),
            },
            Err(e) => format!("❌ Failed to generate sound effect: {}", e),
        }
    } else {
        "❌ Eleven Labs client not available. Set ELEVEN_LABS_API_KEY to enable sound effects."
            .to_string()
    }
}

/// Generate sound effect using Eleven Labs (Gemini version)
async fn execute_generate_sound_effect_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let duration = args.get("duration_seconds").and_then(|v| v.as_f64());
    let prompt_influence = args.get("prompt_influence").and_then(|v| v.as_f64());

    if description.is_empty() || output_file.is_empty() {
        return "❌ Error: description and output_file are required".to_string();
    }

    if let Some(ref elevenlabs_client) = ctx.app_state.elevenlabs_client {
        match elevenlabs_client
            .generate_sound_effect(description, duration, prompt_influence)
            .await
        {
            Ok(audio_bytes) => match tokio::fs::write(&output_file, &audio_bytes).await {
                Ok(_) => format!(
                    "✅ Generated sound effect using Eleven Labs and saved to: {}",
                    output_file
                ),
                Err(e) => format!("❌ Failed to save sound effect: {}", e),
            },
            Err(e) => format!("❌ Failed to generate sound effect: {}", e),
        }
    } else {
        "❌ Eleven Labs client not available. Set ELEVEN_LABS_API_KEY to enable sound effects."
            .to_string()
    }
}

/// Generate music using Eleven Labs Eleven Music (Claude version)
async fn execute_generate_music_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let prompt = args["prompt"].as_str().unwrap_or("");
    let output_file = args["output_file"].as_str().unwrap_or("");
    let duration_seconds = args
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);

    if prompt.is_empty() || output_file.is_empty() {
        return "❌ Error: prompt and output_file are required".to_string();
    }

    let duration_ms = (duration_seconds * 1000.0) as u32;
    if duration_ms < 10000 || duration_ms > 300000 {
        return "❌ Error: duration_seconds must be between 10 and 300 seconds".to_string();
    }

    tracing::info!(
        "🎵 generate_music: Starting music generation - Prompt: '{}', Duration: {}s",
        prompt,
        duration_seconds
    );

    if let Some(ref elevenlabs_client) = ctx.app_state.elevenlabs_client {
        // Step 1: Create music generation task
        tracing::info!("🎵 generate_music: Creating ElevenLabs music generation task...");
        let generation_id = match elevenlabs_client
            .generate_music_task(prompt, duration_ms)
            .await
        {
            Ok(id) => {
                tracing::info!("✅ Music generation task created successfully: {}", id);
                id
            }
            Err(e) => {
                tracing::error!("❌ ElevenLabs music generation task creation FAILED: {}", e);
                return format!("❌ Failed to start music generation (ElevenLabs API error): {}\n\n💡 Possible causes:\n- API quota exceeded\n- Rate limiting\n- Service temporarily unavailable\n\nYou can try again later or proceed without music for now.", e);
            }
        };

        // Step 2: Poll for completion (wait up to 2 minutes)
        let max_attempts = 60; // 60 attempts x 2 seconds = 2 minutes
        for attempt in 0..max_attempts {
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

            match elevenlabs_client.get_music_status(&generation_id).await {
                Ok(status) => {
                    match status.status.as_str() {
                        "completed" => {
                            if let Some(audio_url) = status.audio_url {
                                // Download the audio
                                match elevenlabs_client.download_music(&audio_url).await {
                                    Ok(audio_bytes) => {
                                        match tokio::fs::write(&output_file, &audio_bytes).await {
                                            Ok(_) => return format!("✅ Generated music using Eleven Music and saved to: {} (took {}s)", output_file, attempt * 2),
                                            Err(e) => return format!("❌ Failed to save music file: {}", e),
                                        }
                                    }
                                    Err(e) => return format!("❌ Failed to download music: {}", e),
                                }
                            } else {
                                return "❌ Music generation completed but no audio URL provided"
                                    .to_string();
                            }
                        }
                        "failed" => {
                            let error_msg =
                                status.error.unwrap_or_else(|| "Unknown error".to_string());
                            return format!("❌ Music generation failed: {}", error_msg);
                        }
                        _ => {
                            // Still pending, continue polling
                            tracing::info!("🎵 generate_music: Generation in progress... (attempt {}/{}, {}s elapsed)", attempt + 1, max_attempts, attempt * 2);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to check music status: {}", e);
                }
            }
        }

        "❌ Music generation timed out after 2 minutes".to_string()
    } else {
        "❌ Eleven Labs client not available. Set ELEVEN_LABS_API_KEY to enable music generation."
            .to_string()
    }
}

/// Generate music using Eleven Labs Eleven Music (Gemini version)
async fn execute_generate_music_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    let output_file_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_file = ensure_outputs_directory(output_file_raw);
    let duration_seconds = args
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);

    if prompt.is_empty() || output_file.is_empty() {
        return "❌ Error: prompt and output_file are required".to_string();
    }

    let duration_ms = (duration_seconds * 1000.0) as u32;
    if duration_ms < 10000 || duration_ms > 300000 {
        return "❌ Error: duration_seconds must be between 10 and 300 seconds".to_string();
    }

    tracing::info!(
        "🎵 generate_music: Starting music generation - Prompt: '{}', Duration: {}s",
        prompt,
        duration_seconds
    );

    if let Some(ref elevenlabs_client) = ctx.app_state.elevenlabs_client {
        // Step 1: Create music generation task
        tracing::info!("🎵 generate_music: Creating ElevenLabs music generation task...");
        let generation_id = match elevenlabs_client
            .generate_music_task(prompt, duration_ms)
            .await
        {
            Ok(id) => {
                tracing::info!("✅ Music generation task created successfully: {}", id);
                id
            }
            Err(e) => {
                tracing::error!("❌ ElevenLabs music generation task creation FAILED: {}", e);
                return format!("❌ Failed to start music generation (ElevenLabs API error): {}\n\n💡 Possible causes:\n- API quota exceeded\n- Rate limiting\n- Service temporarily unavailable\n\nYou can try again later or proceed without music for now.", e);
            }
        };

        // Step 2: Poll for completion
        let max_attempts = 60;
        for attempt in 0..max_attempts {
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

            match elevenlabs_client.get_music_status(&generation_id).await {
                Ok(status) => match status.status.as_str() {
                    "completed" => {
                        if let Some(audio_url) = status.audio_url {
                            match elevenlabs_client.download_music(&audio_url).await {
                                Ok(audio_bytes) => {
                                    match tokio::fs::write(&output_file, &audio_bytes).await {
                                            Ok(_) => return format!("✅ Generated music using Eleven Music and saved to: {} (took {}s)", output_file, attempt * 2),
                                            Err(e) => return format!("❌ Failed to save music file: {}", e),
                                        }
                                }
                                Err(e) => return format!("❌ Failed to download music: {}", e),
                            }
                        } else {
                            return "❌ Music generation completed but no audio URL provided"
                                .to_string();
                        }
                    }
                    "failed" => {
                        let error_msg = status.error.unwrap_or_else(|| "Unknown error".to_string());
                        return format!("❌ Music generation failed: {}", error_msg);
                    }
                    _ => {
                        tracing::debug!(
                            "Music generation in progress... (attempt {}/{})",
                            attempt + 1,
                            max_attempts
                        );
                    }
                },
                Err(e) => {
                    tracing::warn!("Failed to check music status: {}", e);
                }
            }
        }

        "❌ Music generation timed out after 2 minutes".to_string()
    } else {
        "❌ Eleven Labs client not available. Set ELEVEN_LABS_API_KEY to enable music generation."
            .to_string()
    }
}

/// Convenience tool: Add voiceover to video in one step (Claude version)
async fn execute_add_voiceover_to_video_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let input_video = args["input_video"].as_str().unwrap_or("");
    let voiceover_text = args["voiceover_text"].as_str().unwrap_or("");
    let output_video = args["output_video"].as_str().unwrap_or("");
    let voice = args
        .get("voice")
        .and_then(|v| v.as_str())
        .unwrap_or("Rachel");

    if input_video.is_empty() || voiceover_text.is_empty() || output_video.is_empty() {
        return "❌ Error: input_video, voiceover_text, and output_video are required".to_string();
    }

    tracing::info!(
        "🎙️ add_voiceover_to_video: Starting voiceover addition - Voice: {}, Text length: {} chars",
        voice,
        voiceover_text.len()
    );

    // Step 1: Generate voiceover audio
    tracing::info!("🎙️ add_voiceover_to_video: Step 1/2 - Generating TTS audio");
    let temp_audio = format!("outputs/temp_voiceover_{}.mp3", uuid::Uuid::new_v4());

    let tts_args = serde_json::json!({
        "text": voiceover_text,
        "output_file": &temp_audio,
        "voice": voice,
    });

    let tts_result = execute_generate_text_to_speech_with_state_claude(&tts_args, ctx).await;
    if tts_result.starts_with("❌") {
        tracing::error!(
            "❌ add_voiceover_to_video: TTS generation failed - {}",
            tts_result
        );
        return format!("❌ Failed to generate voiceover: {}", tts_result);
    }
    tracing::info!("✅ add_voiceover_to_video: TTS audio generated successfully");

    // Step 2: Add audio to video using FFmpeg
    tracing::info!("🎙️ add_voiceover_to_video: Step 2/2 - Adding audio track to video");
    let add_audio_args = serde_json::json!({
        "input_file": input_video,
        "audio_file": &temp_audio,
        "output_file": output_video,
    });

    let result = execute_add_audio_claude(&add_audio_args);

    // Clean up temp audio file
    tracing::info!("🧹 add_voiceover_to_video: Cleaning up temporary audio file");
    let _ = tokio::fs::remove_file(&temp_audio).await;

    if result.starts_with("❌") {
        tracing::error!(
            "❌ add_voiceover_to_video: Failed to add audio - {}",
            result
        );
        format!("❌ Failed to add voiceover to video: {}", result)
    } else if !std::path::Path::new(&output_video).exists() {
        tracing::error!(
            "❌ add_voiceover_to_video: Output file was not created at: {}",
            output_video
        );
        format!(
            "❌ Failed to add voiceover to video: output file was not created at {}",
            output_video
        )
    } else {
        tracing::info!(
            "✅ add_voiceover_to_video: Successfully completed - Output: {}",
            output_video
        );
        format!(
            "✅ Successfully added voiceover ({}) to video and saved to: {}",
            voice, output_video
        )
    }
}

/// Convenience tool: Add voiceover to video in one step (Gemini version)
async fn execute_add_voiceover_to_video_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let input_video = args
        .get("input_video")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let voiceover_text = args
        .get("voiceover_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_video = args
        .get("output_video")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let voice = args
        .get("voice")
        .and_then(|v| v.as_str())
        .unwrap_or("Rachel");

    if input_video.is_empty() || voiceover_text.is_empty() || output_video.is_empty() {
        return "❌ Error: input_video, voiceover_text, and output_video are required".to_string();
    }

    tracing::info!(
        "🎙️ add_voiceover_to_video: Starting voiceover addition - Voice: {}, Text length: {} chars",
        voice,
        voiceover_text.len()
    );

    // Step 1: Generate voiceover audio
    tracing::info!("🎙️ add_voiceover_to_video: Step 1/2 - Generating TTS audio");
    let temp_audio = format!("outputs/temp_voiceover_{}.mp3", uuid::Uuid::new_v4());

    let mut tts_args = HashMap::new();
    tts_args.insert(
        "text".to_string(),
        Value::String(voiceover_text.to_string()),
    );
    tts_args.insert("output_file".to_string(), Value::String(temp_audio.clone()));
    tts_args.insert("voice".to_string(), Value::String(voice.to_string()));

    let tts_result = execute_generate_text_to_speech_with_state_gemini(&tts_args, ctx).await;
    if tts_result.starts_with("❌") {
        return format!("❌ Failed to generate voiceover: {}", tts_result);
    }

    // Step 2: Add audio to video using FFmpeg
    let mut add_audio_args = HashMap::new();
    add_audio_args.insert(
        "input_file".to_string(),
        Value::String(input_video.to_string()),
    );
    add_audio_args.insert("audio_file".to_string(), Value::String(temp_audio.clone()));
    add_audio_args.insert(
        "output_file".to_string(),
        Value::String(output_video.to_string()),
    );

    let result = execute_add_audio_gemini(&add_audio_args);

    // Clean up temp audio file
    tracing::info!("🧹 add_voiceover_to_video: Cleaning up temporary audio file");
    let _ = tokio::fs::remove_file(&temp_audio).await;

    if result.starts_with("❌") {
        tracing::error!(
            "❌ add_voiceover_to_video: Failed to add audio - {}",
            result
        );
        format!("❌ Failed to add voiceover to video: {}", result)
    } else if !std::path::Path::new(&output_video).exists() {
        tracing::error!(
            "❌ add_voiceover_to_video: Output file was not created at: {}",
            output_video
        );
        format!(
            "❌ Failed to add voiceover to video: output file was not created at {}",
            output_video
        )
    } else {
        tracing::info!(
            "✅ add_voiceover_to_video: Successfully completed - Output: {}",
            output_video
        );
        format!(
            "✅ Successfully added voiceover ({}) to video and saved to: {}",
            voice, output_video
        )
    }
}

async fn execute_transcribe_audio_url_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let audio_url = args
        .get("audio_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let language = args
        .get("language")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let hotwords = args
        .get("hotwords")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|word| word.trim().to_string())
                .filter(|word| !word.is_empty())
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();

    if audio_url.is_empty() {
        return "❌ Error: audio_url is required".to_string();
    }

    let Some(ref vibevoice_client) = ctx.app_state.vibevoice_client else {
        return "❌ VibeVoice client not available. Set VIBEVOICE_SERVICE_URL to enable transcription.".to_string();
    };

    let metadata = serde_json::json!({
        "pipeline": "videosync-rust",
        "tool": "transcribe_audio_url",
        "session_id": ctx.session_id,
    });

    match vibevoice_client
        .transcribe_url(audio_url, &hotwords, language, None, Some(metadata))
        .await
    {
        Ok(payload) => format_transcription_result(&payload),
        Err(e) => format!("❌ Failed to transcribe audio with VibeVoice: {}", e),
    }
}

async fn execute_transcribe_audio_url_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let audio_url = args
        .get("audio_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let language = args
        .get("language")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let hotwords = args
        .get("hotwords")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|word| word.trim().to_string())
                .filter(|word| !word.is_empty())
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();

    if audio_url.is_empty() {
        return "❌ Error: audio_url is required".to_string();
    }

    let Some(ref vibevoice_client) = ctx.app_state.vibevoice_client else {
        return "❌ VibeVoice client not available. Set VIBEVOICE_SERVICE_URL to enable transcription.".to_string();
    };

    let metadata = serde_json::json!({
        "pipeline": "videosync-rust",
        "tool": "transcribe_audio_url",
        "session_id": ctx.session_id,
    });

    match vibevoice_client
        .transcribe_url(audio_url, &hotwords, language, None, Some(metadata))
        .await
    {
        Ok(payload) => format_transcription_result(&payload),
        Err(e) => format!("❌ Failed to transcribe audio with VibeVoice: {}", e),
    }
}

// ============================================================================
// CHAT TITLE MANAGEMENT TOOLS
// ============================================================================

/// Set a descriptive title for the current chat session (Claude version)
async fn execute_set_chat_title_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let title = args["title"].as_str().unwrap_or("");

    if title.is_empty() {
        return "❌ Error: title is required".to_string();
    }

    if title.len() > 100 {
        return "❌ Error: title must be 100 characters or less".to_string();
    }

    // Update chat session title in database
    let session_id = &ctx.session_id;
    let pool = &ctx.app_state.db_pool;

    let result: Result<(), sqlx::Error> = sqlx::query(
        "UPDATE chat_sessions SET title = $1, updated_at = NOW() WHERE session_uuid = $2",
    )
    .bind(title)
    .bind(session_id)
    .execute(pool)
    .await
    .map(|_| ());

    match result {
        Ok(_) => {
            tracing::info!("✏️ Updated chat title to: {}", title);
            format!("✅ Chat title updated to: \"{}\"", title)
        }
        Err(e) => {
            tracing::error!("Failed to update chat title: {}", e);
            format!("❌ Failed to update chat title: {}", e)
        }
    }
}

/// Set a descriptive title for the current chat session (Gemini version)
async fn execute_set_chat_title_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let title = args.get("title").and_then(|v| v.as_str()).unwrap_or("");

    if title.is_empty() {
        return "❌ Error: title is required".to_string();
    }

    if title.len() > 100 {
        return "❌ Error: title must be 100 characters or less".to_string();
    }

    // Update chat session title in database
    let session_id = &ctx.session_id;
    let pool = &ctx.app_state.db_pool;

    let result: Result<(), sqlx::Error> = sqlx::query(
        "UPDATE chat_sessions SET title = $1, updated_at = NOW() WHERE session_uuid = $2",
    )
    .bind(title)
    .bind(session_id)
    .execute(pool)
    .await
    .map(|_| ());

    match result {
        Ok(_) => {
            tracing::info!("✏️ Updated chat title to: {}", title);
            format!("✅ Chat title updated to: \"{}\"", title)
        }
        Err(e) => {
            tracing::error!("Failed to update chat title: {}", e);
            format!("❌ Failed to update chat title: {}", e)
        }
    }
}

// ============================================================================
// YOUTUBE INTEGRATION TOOL EXECUTORS (READ-ONLY RESEARCH TOOLS - PHASE 1)
// ============================================================================

/// Optimize YouTube metadata using AI
async fn execute_optimize_youtube_metadata_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let video_path = args["video_path"].as_str().unwrap_or("");
    let audience = args
        .get("target_audience")
        .and_then(|v| v.as_str())
        .unwrap_or("general");
    let style = args
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("professional");

    if video_path.is_empty()
        || (!is_cloud_url(video_path) && !std::path::Path::new(video_path).exists())
    {
        return format!("❌ Video not found: {}", video_path);
    }

    tracing::info!("🎯 Optimizing YouTube metadata: {}", video_path);

    let info = match crate::core::analyze_video(video_path) {
        Ok(i) => i,
        Err(e) => return format!("❌ Analysis failed: {}", e),
    };

    let resolution = format!("{}x{}", info.width, info.height);
    let duration_min = (info.duration_seconds / 60.0) as i32;

    let prompt = format!(
        "Generate YouTube SEO metadata:\nDuration: {}s ({}min), Resolution: {}\nAudience: {}, Style: {}\n\nProvide: TITLE, DESCRIPTION, TAGS",
        info.duration_seconds as i32, duration_min, resolution, audience, style
    );

    let metadata = match crate::llm_utils::generate_text_fast(
        ctx.app_state.qwen_client.as_ref(),
        ctx.app_state.deepseek_client.as_ref(),
        ctx.app_state.gemini_client.as_ref(),
        &prompt,
    )
    .await
    {
        Ok(t) => t,
        Err(_) => "❌ AI generation failed".to_string(),
    };

    format!(
        "✅ YouTube Metadata Optimization\n\n📹 Video: {}\n🎯 Audience: {}\n🎨 Style: {}\n\n{}",
        video_path, audience, style, metadata
    )
}

async fn execute_optimize_youtube_metadata_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    execute_optimize_youtube_metadata_with_state_claude(
        &serde_json::to_value(args).unwrap_or_default(),
        ctx,
    )
    .await
}

/// Analyze YouTube performance
async fn execute_analyze_youtube_performance_with_state_claude(
    args: &Value,
    _ctx: &ToolExecutionContext,
) -> String {
    let video_id = args["video_id"].as_str().unwrap_or("");
    let _days = args
        .get("date_range_days")
        .and_then(|v| v.as_i64())
        .unwrap_or(30)
        .min(365) as i32;

    if video_id.is_empty() {
        return "❌ video_id required".to_string();
    }

    "This capability is not available in production yet. The analytics integration endpoint still needs implementation before it can return real data.".to_string()
}

async fn execute_analyze_youtube_performance_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    execute_analyze_youtube_performance_with_state_claude(
        &serde_json::to_value(args).unwrap_or_default(),
        ctx,
    )
    .await
}

/// Suggest content ideas
async fn execute_suggest_content_ideas_with_state_claude(
    _args: &Value,
    _ctx: &ToolExecutionContext,
) -> String {
    "This capability is not available in production yet. The content-strategy endpoint still needs implementation before it can produce a real result.".to_string()
}

async fn execute_suggest_content_ideas_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    execute_suggest_content_ideas_with_state_claude(
        &serde_json::to_value(args).unwrap_or_default(),
        ctx,
    )
    .await
}

/// Search YouTube trends
async fn execute_search_youtube_trends_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let query = args.get("query").and_then(|v| v.as_str());
    let region = args
        .get("region_code")
        .and_then(|v| v.as_str())
        .unwrap_or("US");
    let max = args
        .get("max_results")
        .and_then(|v| v.as_i64())
        .unwrap_or(10)
        .min(50) as i32;

    let youtube = match ctx.app_state.youtube_client.as_ref() {
        Some(c) => c,
        None => return "❌ YouTube unavailable".to_string(),
    };

    let results = if let Some(q) = query {
        youtube
            .search_videos(None, q, max, Some("viewCount"))
            .await
            .map(|r| {
                r.items
                    .iter()
                    .map(|v| format!("🎬 {}", v.snippet.title))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|e| format!("❌ {}", e))
    } else {
        youtube
            .get_trending_videos(Some(region), None, max)
            .await
            .map(|r| {
                r.items
                    .iter()
                    .map(|v| format!("🔥 {} ({})", v.snippet.title, v.statistics.view_count))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|e| format!("❌ {}", e))
    };

    format!("✅ Trends ({})\n\n{}", region, results)
}

async fn execute_search_youtube_trends_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    execute_search_youtube_trends_with_state_claude(
        &serde_json::to_value(args).unwrap_or_default(),
        ctx,
    )
    .await
}

/// Search for YouTube channels
async fn execute_search_youtube_channels_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let query = args["query"].as_str().unwrap_or("");
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_i64())
        .unwrap_or(10)
        .min(50) as i32;
    let order = args.get("order").and_then(|v| v.as_str());

    if query.is_empty() {
        return "❌ Error: query is required".to_string();
    }

    tracing::info!("🔍 Searching YouTube channels: {}", query);

    let youtube = match ctx.app_state.youtube_client.as_ref() {
        Some(c) => c,
        None => return "❌ YouTube client not available".to_string(),
    };

    match youtube
        .search_channels(None, query, max_results, order)
        .await
    {
        Ok(response) => {
            let channels: Vec<String> = response
                .items
                .iter()
                .map(|item| {
                    format!(
                        "📺 {}\n   Channel ID: {}\n   Description: {}\n   Created: {}",
                        item.snippet.title,
                        item.snippet.channel_id,
                        if item.snippet.description.chars().count() > 100 {
                            format!(
                                "{}...",
                                item.snippet
                                    .description
                                    .chars()
                                    .take(100)
                                    .collect::<String>()
                            )
                        } else {
                            item.snippet.description.clone()
                        },
                        item.snippet.published_at
                    )
                })
                .collect();

            if channels.is_empty() {
                format!("No channels found for: {}", query)
            } else {
                format!(
                    "✅ YouTube Channel Search Results for '{}'\n\nFound {} channels:\n\n{}",
                    query,
                    channels.len(),
                    channels.join("\n\n")
                )
            }
        }
        Err(e) => format!("❌ Channel search failed: {}", e),
    }
}

async fn execute_search_youtube_channels_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    execute_search_youtube_channels_with_state_claude(
        &serde_json::to_value(args).unwrap_or_default(),
        ctx,
    )
    .await
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 1 (Wire existing Rust functions)
// ============================================================================

fn execute_create_thumbnail_hd_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let timestamp = args
        .get("timestamp")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(720) as u32;
    crate::transform::create_thumbnail_scaled(input, &output, timestamp, width, height)
        .unwrap_or_else(|e| e)
}

fn execute_create_thumbnail_hd_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let timestamp = args
        .get("timestamp")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(720) as u32;
    crate::transform::create_thumbnail_scaled(input, &output, timestamp, width, height)
        .unwrap_or_else(|e| e)
}

fn execute_get_video_duration_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    match crate::core::get_video_duration(input) {
        Ok(dur) => format!("Duration: {} seconds", dur),
        Err(e) => e,
    }
}

fn execute_get_video_duration_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match crate::core::get_video_duration(input) {
        Ok(dur) => format!("Duration: {} seconds", dur),
        Err(e) => e,
    }
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 2 (Color Grading)
// ============================================================================

fn execute_adjust_hue_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue_degrees = args
        .get("hue_degrees")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let saturation_factor = args
        .get("saturation_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::adjust_hue(input, &output, hue_degrees, saturation_factor).unwrap_or_else(|e| e)
}

fn execute_adjust_hue_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue_degrees = args
        .get("hue_degrees")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let saturation_factor = args
        .get("saturation_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::adjust_hue(input, &output, hue_degrees, saturation_factor).unwrap_or_else(|e| e)
}

fn execute_color_balance_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shadows = (
        args.get("shadows_r")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("shadows_g")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("shadows_b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    );
    let midtones = (
        args.get("midtones_r")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("midtones_g")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("midtones_b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    );
    let highlights = (
        args.get("highlights_r")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("highlights_g")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("highlights_b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    );
    crate::visual::color_balance(input, &output, shadows, midtones, highlights)
        .unwrap_or_else(|e| e)
}

fn execute_color_balance_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shadows = (
        args.get("shadows_r")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("shadows_g")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("shadows_b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    );
    let midtones = (
        args.get("midtones_r")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("midtones_g")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("midtones_b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    );
    let highlights = (
        args.get("highlights_r")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("highlights_g")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        args.get("highlights_b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    );
    crate::visual::color_balance(input, &output, shadows, midtones, highlights)
        .unwrap_or_else(|e| e)
}

fn execute_normalize_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let smoothing = args.get("smoothing").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::normalize_video(input, &output, smoothing).unwrap_or_else(|e| e)
}

fn execute_normalize_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let smoothing = args.get("smoothing").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::normalize_video(input, &output, smoothing).unwrap_or_else(|e| e)
}

fn execute_apply_lut_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lut_file = args.get("lut_file").and_then(|v| v.as_str()).unwrap_or("");
    let interp = args
        .get("interp")
        .and_then(|v| v.as_str())
        .unwrap_or("tetrahedral");
    crate::visual::apply_lut(input, &output, lut_file, interp).unwrap_or_else(|e| e)
}

fn execute_apply_lut_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lut_file = args.get("lut_file").and_then(|v| v.as_str()).unwrap_or("");
    let interp = args
        .get("interp")
        .and_then(|v| v.as_str())
        .unwrap_or("tetrahedral");
    crate::visual::apply_lut(input, &output, lut_file, interp).unwrap_or_else(|e| e)
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 3 (Denoising & Sharpening)
// ============================================================================

fn execute_denoise_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma_spatial = args
        .get("luma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(4.0);
    let luma_temporal = args
        .get("luma_temporal")
        .and_then(|v| v.as_f64())
        .unwrap_or(6.0);
    let chroma_spatial = args
        .get("chroma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(3.0);
    let chroma_temporal = args
        .get("chroma_temporal")
        .and_then(|v| v.as_f64())
        .unwrap_or(4.5);
    crate::visual::denoise_video(
        input,
        &output,
        luma_spatial,
        luma_temporal,
        chroma_spatial,
        chroma_temporal,
    )
    .unwrap_or_else(|e| e)
}

fn execute_denoise_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma_spatial = args
        .get("luma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(4.0);
    let luma_temporal = args
        .get("luma_temporal")
        .and_then(|v| v.as_f64())
        .unwrap_or(6.0);
    let chroma_spatial = args
        .get("chroma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(3.0);
    let chroma_temporal = args
        .get("chroma_temporal")
        .and_then(|v| v.as_f64())
        .unwrap_or(4.5);
    crate::visual::denoise_video(
        input,
        &output,
        luma_spatial,
        luma_temporal,
        chroma_spatial,
        chroma_temporal,
    )
    .unwrap_or_else(|e| e)
}

fn execute_unsharp_mask_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma_msize_x = args
        .get("luma_msize_x")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as u32;
    let luma_msize_y = args
        .get("luma_msize_y")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as u32;
    let luma_amount = args
        .get("luma_amount")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::unsharp_mask(input, &output, luma_msize_x, luma_msize_y, luma_amount)
        .unwrap_or_else(|e| e)
}

fn execute_unsharp_mask_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma_msize_x = args
        .get("luma_msize_x")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as u32;
    let luma_msize_y = args
        .get("luma_msize_y")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as u32;
    let luma_amount = args
        .get("luma_amount")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::unsharp_mask(input, &output, luma_msize_x, luma_msize_y, luma_amount)
        .unwrap_or_else(|e| e)
}

fn execute_reduce_noise_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(8.0);
    let research_size = args
        .get("research_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(15) as u32;
    let patch_size = args.get("patch_size").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::reduce_noise(input, &output, strength, research_size, patch_size)
        .unwrap_or_else(|e| e)
}

fn execute_reduce_noise_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(8.0);
    let research_size = args
        .get("research_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(15) as u32;
    let patch_size = args.get("patch_size").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::reduce_noise(input, &output, strength, research_size, patch_size)
        .unwrap_or_else(|e| e)
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 4 (Audio Processing)
// ============================================================================

fn execute_compress_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold_db = args
        .get("threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-20.0);
    let ratio = args.get("ratio").and_then(|v| v.as_f64()).unwrap_or(4.0);
    let attack_ms = args
        .get("attack_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let release_ms = args
        .get("release_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(250.0);
    let makeup_gain_db = args
        .get("makeup_gain_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::audio::compress_audio(
        input,
        &output,
        threshold_db,
        ratio,
        attack_ms,
        release_ms,
        makeup_gain_db,
    )
    .unwrap_or_else(|e| e)
}

fn execute_compress_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold_db = args
        .get("threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-20.0);
    let ratio = args.get("ratio").and_then(|v| v.as_f64()).unwrap_or(4.0);
    let attack_ms = args
        .get("attack_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let release_ms = args
        .get("release_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(250.0);
    let makeup_gain_db = args
        .get("makeup_gain_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::audio::compress_audio(
        input,
        &output,
        threshold_db,
        ratio,
        attack_ms,
        release_ms,
        makeup_gain_db,
    )
    .unwrap_or_else(|e| e)
}

fn execute_normalize_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let target_lufs = args
        .get("target_lufs")
        .and_then(|v| v.as_f64())
        .unwrap_or(-16.0);
    let loudness_range_target = args
        .get("loudness_range_target")
        .and_then(|v| v.as_f64())
        .unwrap_or(11.0);
    let true_peak_dbtp = args
        .get("true_peak_dbtp")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    crate::audio::normalize_audio(
        input,
        &output,
        target_lufs,
        loudness_range_target,
        true_peak_dbtp,
    )
    .unwrap_or_else(|e| e)
}

fn execute_normalize_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let target_lufs = args
        .get("target_lufs")
        .and_then(|v| v.as_f64())
        .unwrap_or(-16.0);
    let loudness_range_target = args
        .get("loudness_range_target")
        .and_then(|v| v.as_f64())
        .unwrap_or(11.0);
    let true_peak_dbtp = args
        .get("true_peak_dbtp")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    crate::audio::normalize_audio(
        input,
        &output,
        target_lufs,
        loudness_range_target,
        true_peak_dbtp,
    )
    .unwrap_or_else(|e| e)
}

fn execute_equalize_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency_hz = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(1000.0);
    let gain_db = args.get("gain_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bandwidth_hz = args
        .get("bandwidth_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(200.0);
    let eq_type = args
        .get("eq_type")
        .and_then(|v| v.as_str())
        .unwrap_or("peak");
    crate::audio::equalize_audio(input, &output, frequency_hz, gain_db, bandwidth_hz, eq_type)
        .unwrap_or_else(|e| e)
}

fn execute_equalize_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency_hz = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(1000.0);
    let gain_db = args.get("gain_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bandwidth_hz = args
        .get("bandwidth_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(200.0);
    let eq_type = args
        .get("eq_type")
        .and_then(|v| v.as_str())
        .unwrap_or("peak");
    crate::audio::equalize_audio(input, &output, frequency_hz, gain_db, bandwidth_hz, eq_type)
        .unwrap_or_else(|e| e)
}

fn execute_gate_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold_db = args
        .get("threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-40.0);
    let ratio = args.get("ratio").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let attack_ms = args
        .get("attack_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let release_ms = args
        .get("release_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(250.0);
    crate::audio::gate_audio(input, &output, threshold_db, ratio, attack_ms, release_ms)
        .unwrap_or_else(|e| e)
}

fn execute_gate_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold_db = args
        .get("threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-40.0);
    let ratio = args.get("ratio").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let attack_ms = args
        .get("attack_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let release_ms = args
        .get("release_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(250.0);
    crate::audio::gate_audio(input, &output, threshold_db, ratio, attack_ms, release_ms)
        .unwrap_or_else(|e| e)
}

fn execute_denoise_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let noise_floor_db = args
        .get("noise_floor_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-40.0);
    let noise_reduction_db = args
        .get("noise_reduction_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(12.0);
    let track_noise = args
        .get("track_noise")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::denoise_audio(
        input,
        &output,
        noise_floor_db,
        noise_reduction_db,
        track_noise,
    )
    .unwrap_or_else(|e| e)
}

fn execute_denoise_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let noise_floor_db = args
        .get("noise_floor_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-40.0);
    let noise_reduction_db = args
        .get("noise_reduction_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(12.0);
    let track_noise = args
        .get("track_noise")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::denoise_audio(
        input,
        &output,
        noise_floor_db,
        noise_reduction_db,
        track_noise,
    )
    .unwrap_or_else(|e| e)
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 5 (Video Composition & Layout)
// ============================================================================

fn execute_pad_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let x_offset = args.get("x_offset").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y_offset = args.get("y_offset").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::visual::pad_video(input, &output, width, height, x_offset, y_offset, color)
        .unwrap_or_else(|e| e)
}

fn execute_pad_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let x_offset = args.get("x_offset").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y_offset = args.get("y_offset").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::visual::pad_video(input, &output, width, height, x_offset, y_offset, color)
        .unwrap_or_else(|e| e)
}

fn execute_blend_videos_claude(args: &Value) -> String {
    let input1 = args
        .get("input_file1")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input2 = args
        .get("input_file2")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let blend_mode = args
        .get("blend_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("overlay");
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::blend_videos(input1, input2, &output, blend_mode, opacity).unwrap_or_else(|e| e)
}

fn execute_blend_videos_gemini(args: &HashMap<String, Value>) -> String {
    let input1 = args
        .get("input_file1")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input2 = args
        .get("input_file2")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let blend_mode = args
        .get("blend_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("overlay");
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::blend_videos(input1, input2, &output, blend_mode, opacity).unwrap_or_else(|e| e)
}

fn execute_stack_videos_claude(args: &Value) -> String {
    let input1 = args
        .get("input_file1")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input2 = args
        .get("input_file2")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let direction = args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("horizontal");
    crate::visual::stack_videos(input1, input2, &output, direction).unwrap_or_else(|e| e)
}

fn execute_stack_videos_gemini(args: &HashMap<String, Value>) -> String {
    let input1 = args
        .get("input_file1")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input2 = args
        .get("input_file2")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let direction = args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("horizontal");
    crate::visual::stack_videos(input1, input2, &output, direction).unwrap_or_else(|e| e)
}

fn execute_add_vignette_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let angle = args
        .get("angle")
        .and_then(|v| v.as_f64())
        .unwrap_or(std::f64::consts::PI / 4.0);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("forward");
    crate::visual::add_vignette(input, &output, angle, mode).unwrap_or_else(|e| e)
}

fn execute_add_vignette_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let angle = args
        .get("angle")
        .and_then(|v| v.as_f64())
        .unwrap_or(std::f64::consts::PI / 4.0);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("forward");
    crate::visual::add_vignette(input, &output, angle, mode).unwrap_or_else(|e| e)
}

fn execute_draw_box_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white");
    let thickness = args.get("thickness").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
    crate::visual::draw_box(input, &output, x, y, width, height, color, thickness)
        .unwrap_or_else(|e| e)
}

fn execute_draw_box_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white");
    let thickness = args.get("thickness").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
    crate::visual::draw_box(input, &output, x, y, width, height, color, thickness)
        .unwrap_or_else(|e| e)
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 6 (Motion, Time & Frame Effects)
// ============================================================================

fn execute_reverse_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::transform::reverse_video(input, &output).unwrap_or_else(|e| e)
}

fn execute_reverse_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::transform::reverse_video(input, &output).unwrap_or_else(|e| e)
}

fn execute_loop_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let loop_count = args.get("loop_count").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
    let loop_duration_sec = args
        .get("loop_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    crate::transform::loop_video(input, &output, loop_count, loop_duration_sec)
        .unwrap_or_else(|e| e)
}

fn execute_loop_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let loop_count = args.get("loop_count").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
    let loop_duration_sec = args
        .get("loop_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    crate::transform::loop_video(input, &output, loop_count, loop_duration_sec)
        .unwrap_or_else(|e| e)
}

fn execute_zoompan_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let zoom_factor = args
        .get("zoom_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.5);
    let x_expr = args
        .get("x_expr")
        .and_then(|v| v.as_str())
        .unwrap_or("iw/2-(iw/zoom/2)");
    let y_expr = args
        .get("y_expr")
        .and_then(|v| v.as_str())
        .unwrap_or("ih/2-(ih/zoom/2)");
    let duration_frames = args
        .get("duration_frames")
        .and_then(|v| v.as_u64())
        .unwrap_or(125) as u32;
    let fps = args.get("fps").and_then(|v| v.as_u64()).unwrap_or(25) as u32;
    crate::visual::zoompan(
        input,
        &output,
        zoom_factor,
        x_expr,
        y_expr,
        duration_frames,
        fps,
    )
    .unwrap_or_else(|e| e)
}

fn execute_zoompan_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let zoom_factor = args
        .get("zoom_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.5);
    let x_expr = args
        .get("x_expr")
        .and_then(|v| v.as_str())
        .unwrap_or("iw/2-(iw/zoom/2)");
    let y_expr = args
        .get("y_expr")
        .and_then(|v| v.as_str())
        .unwrap_or("ih/2-(ih/zoom/2)");
    let duration_frames = args
        .get("duration_frames")
        .and_then(|v| v.as_u64())
        .unwrap_or(125) as u32;
    let fps = args.get("fps").and_then(|v| v.as_u64()).unwrap_or(25) as u32;
    crate::visual::zoompan(
        input,
        &output,
        zoom_factor,
        x_expr,
        y_expr,
        duration_frames,
        fps,
    )
    .unwrap_or_else(|e| e)
}

fn execute_minterpolate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fps_target = args
        .get("fps_target")
        .and_then(|v| v.as_u64())
        .unwrap_or(60) as u32;
    let mi_mode = args
        .get("mi_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("mci");
    crate::visual::minterpolate(input, &output, fps_target, mi_mode).unwrap_or_else(|e| e)
}

fn execute_minterpolate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fps_target = args
        .get("fps_target")
        .and_then(|v| v.as_u64())
        .unwrap_or(60) as u32;
    let mi_mode = args
        .get("mi_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("mci");
    crate::visual::minterpolate(input, &output, fps_target, mi_mode).unwrap_or_else(|e| e)
}

// ============================================================================
// NEW TOOL EXECUTORS — BATCH 7 (Media Analysis Tools)
// ============================================================================

fn execute_detect_scene_changes_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(40.0);
    crate::core::detect_scene_changes(input, threshold).unwrap_or_else(|e| e)
}

fn execute_detect_scene_changes_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(40.0);
    crate::core::detect_scene_changes(input, threshold).unwrap_or_else(|e| e)
}

fn execute_measure_loudness_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::core::measure_loudness(input).unwrap_or_else(|e| e)
}

fn execute_measure_loudness_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::core::measure_loudness(input).unwrap_or_else(|e| e)
}

fn execute_detect_silence_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let noise_tolerance_db = args
        .get("noise_tolerance_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-60.0);
    let min_duration_sec = args
        .get("min_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    crate::core::detect_silence(input, noise_tolerance_db, min_duration_sec).unwrap_or_else(|e| e)
}

fn execute_detect_silence_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let noise_tolerance_db = args
        .get("noise_tolerance_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-60.0);
    let min_duration_sec = args
        .get("min_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    crate::core::detect_silence(input, noise_tolerance_db, min_duration_sec).unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 8 — Advanced Color Grading executor functions
// ============================================================================

fn execute_adjust_curves_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let master = args.get("master").and_then(|v| v.as_str()).unwrap_or("");
    let red = args
        .get("red_channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let green = args
        .get("green_channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let blue = args
        .get("blue_channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::adjust_curves(input, &output, preset, master, red, green, blue)
        .unwrap_or_else(|e| e)
}

fn execute_adjust_curves_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let master = args.get("master").and_then(|v| v.as_str()).unwrap_or("");
    let red = args
        .get("red_channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let green = args
        .get("green_channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let blue = args
        .get("blue_channel")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::adjust_curves(input, output, preset, master, red, green, blue)
        .unwrap_or_else(|e| e)
}

fn execute_adjust_levels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rimin = args.get("rimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rimax = args.get("rimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gimin = args.get("gimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gimax = args.get("gimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bimin = args.get("bimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bimax = args.get("bimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let romin = args.get("romin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let romax = args.get("romax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gomin = args.get("gomin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gomax = args.get("gomax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bomin = args.get("bomin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bomax = args.get("bomax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::adjust_levels(
        input, &output, rimin, rimax, gimin, gimax, bimin, bimax, romin, romax, gomin, gomax,
        bomin, bomax,
    )
    .unwrap_or_else(|e| e)
}

fn execute_adjust_levels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let rimin = args.get("rimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rimax = args.get("rimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gimin = args.get("gimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gimax = args.get("gimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bimin = args.get("bimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bimax = args.get("bimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let romin = args.get("romin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let romax = args.get("romax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gomin = args.get("gomin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gomax = args.get("gomax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bomin = args.get("bomin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bomax = args.get("bomax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::adjust_levels(
        input, output, rimin, rimax, gimin, gimax, bimin, bimax, romin, romax, gomin, gomax, bomin,
        bomax,
    )
    .unwrap_or_else(|e| e)
}

fn execute_split_tone_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shadow_hue = args
        .get("shadow_hue")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let shadow_sat = args
        .get("shadow_saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let highlight_hue = args
        .get("highlight_hue")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let highlight_sat = args
        .get("highlight_saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let balance = args.get("balance").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::split_tone(
        input,
        &output,
        shadow_hue,
        shadow_sat,
        highlight_hue,
        highlight_sat,
        balance,
    )
    .unwrap_or_else(|e| e)
}

fn execute_split_tone_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let shadow_hue = args
        .get("shadow_hue")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let shadow_sat = args
        .get("shadow_saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let highlight_hue = args
        .get("highlight_hue")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let highlight_sat = args
        .get("highlight_saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let balance = args.get("balance").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::split_tone(
        input,
        output,
        shadow_hue,
        shadow_sat,
        highlight_hue,
        highlight_sat,
        balance,
    )
    .unwrap_or_else(|e| e)
}

fn execute_convert_colorspace_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let colorspace = args["colorspace"].as_str().unwrap_or("bt709");
    let trc = args
        .get("transfer_characteristics")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let primaries = args
        .get("color_primaries")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::convert_colorspace(input, &output, colorspace, trc, primaries)
        .unwrap_or_else(|e| e)
}

fn execute_convert_colorspace_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let colorspace = args
        .get("colorspace")
        .and_then(|v| v.as_str())
        .unwrap_or("bt709");
    let trc = args
        .get("transfer_characteristics")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let primaries = args
        .get("color_primaries")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::convert_colorspace(input, output, colorspace, trc, primaries)
        .unwrap_or_else(|e| e)
}

fn execute_apply_tonemap_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let algorithm = args["algorithm"].as_str().unwrap_or("reinhard");
    let peak = args.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let desat = args.get("desat").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::visual::apply_tonemap(input, &output, algorithm, peak, desat).unwrap_or_else(|e| e)
}

fn execute_apply_tonemap_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let algorithm = args
        .get("algorithm")
        .and_then(|v| v.as_str())
        .unwrap_or("reinhard");
    let peak = args.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let desat = args.get("desat").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::visual::apply_tonemap(input, output, algorithm, peak, desat).unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 9 — Audio Tone Shaping executor functions
// ============================================================================

fn execute_filter_highpass_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let freq = args["frequency_hz"].as_f64().unwrap_or(80.0);
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let width = args
        .get("width_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.707);
    crate::audio::filter_highpass(input, &output, freq, poles, width).unwrap_or_else(|e| e)
}

fn execute_filter_highpass_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let freq = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(80.0);
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let width = args
        .get("width_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.707);
    crate::audio::filter_highpass(input, output, freq, poles, width).unwrap_or_else(|e| e)
}

fn execute_filter_lowpass_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let freq = args["frequency_hz"].as_f64().unwrap_or(8000.0);
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let width = args
        .get("width_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.707);
    crate::audio::filter_lowpass(input, &output, freq, poles, width).unwrap_or_else(|e| e)
}

fn execute_filter_lowpass_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let freq = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(8000.0);
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let width = args
        .get("width_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.707);
    crate::audio::filter_lowpass(input, output, freq, poles, width).unwrap_or_else(|e| e)
}

fn execute_adjust_bass_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let gain_db = args["gain_db"].as_f64().unwrap_or(0.0);
    let freq = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(100.0);
    let width = args.get("width_hz").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::adjust_bass(input, &output, gain_db, freq, width).unwrap_or_else(|e| e)
}

fn execute_adjust_bass_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let gain_db = args.get("gain_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let freq = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(100.0);
    let width = args.get("width_hz").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::adjust_bass(input, output, gain_db, freq, width).unwrap_or_else(|e| e)
}

fn execute_adjust_treble_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let gain_db = args["gain_db"].as_f64().unwrap_or(0.0);
    let freq = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width_hz").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::adjust_treble(input, &output, gain_db, freq, width).unwrap_or_else(|e| e)
}

fn execute_adjust_treble_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let gain_db = args.get("gain_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let freq = args
        .get("frequency_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width_hz").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::adjust_treble(input, output, gain_db, freq, width).unwrap_or_else(|e| e)
}

fn execute_audio_compand_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let attacks = args
        .get("attacks")
        .and_then(|v| v.as_str())
        .unwrap_or("0.3");
    let decays = args.get("decays").and_then(|v| v.as_str()).unwrap_or("0.8");
    let points = args
        .get("points")
        .and_then(|v| v.as_str())
        .unwrap_or("-70/-70 -60/-20 1/0");
    let soft_knee = args
        .get("soft_knee_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.01);
    let gain = args.get("gain_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::audio_compand(input, &output, attacks, decays, points, soft_knee, gain)
        .unwrap_or_else(|e| e)
}

fn execute_audio_compand_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let attacks = args
        .get("attacks")
        .and_then(|v| v.as_str())
        .unwrap_or("0.3");
    let decays = args.get("decays").and_then(|v| v.as_str()).unwrap_or("0.8");
    let points = args
        .get("points")
        .and_then(|v| v.as_str())
        .unwrap_or("-70/-70 -60/-20 1/0");
    let soft_knee = args
        .get("soft_knee_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.01);
    let gain = args.get("gain_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::audio_compand(input, output, attacks, decays, points, soft_knee, gain)
        .unwrap_or_else(|e| e)
}

fn execute_add_audio_delay_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let delays_ms = args["delays_ms"].as_str().unwrap_or("500");
    let all_channels = args
        .get("all_channels")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    crate::audio::add_audio_delay(input, &output, delays_ms, all_channels).unwrap_or_else(|e| e)
}

fn execute_add_audio_delay_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let delays_ms = args
        .get("delays_ms")
        .and_then(|v| v.as_str())
        .unwrap_or("500");
    let all_channels = args
        .get("all_channels")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    crate::audio::add_audio_delay(input, output, delays_ms, all_channels).unwrap_or_else(|e| e)
}

fn execute_add_phaser_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let in_gain = args.get("in_gain").and_then(|v| v.as_f64()).unwrap_or(0.4);
    let out_gain = args
        .get("out_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.74);
    let delay = args.get("delay_ms").and_then(|v| v.as_f64()).unwrap_or(3.0);
    let decay = args.get("decay").and_then(|v| v.as_f64()).unwrap_or(0.4);
    let speed = args.get("speed_hz").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let phaser_type = args
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("triangular");
    crate::audio::add_phaser(
        input,
        &output,
        in_gain,
        out_gain,
        delay,
        decay,
        speed,
        phaser_type,
    )
    .unwrap_or_else(|e| e)
}

fn execute_add_phaser_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let in_gain = args.get("in_gain").and_then(|v| v.as_f64()).unwrap_or(0.4);
    let out_gain = args
        .get("out_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.74);
    let delay = args.get("delay_ms").and_then(|v| v.as_f64()).unwrap_or(3.0);
    let decay = args.get("decay").and_then(|v| v.as_f64()).unwrap_or(0.4);
    let speed = args.get("speed_hz").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let phaser_type = args
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("triangular");
    crate::audio::add_phaser(
        input,
        output,
        in_gain,
        out_gain,
        delay,
        decay,
        speed,
        phaser_type,
    )
    .unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 10 — Audio Restoration executor functions
// ============================================================================

fn execute_remove_clicks_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let window = args
        .get("window_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(55.0);
    let overlap = args
        .get("overlap_pct")
        .and_then(|v| v.as_f64())
        .unwrap_or(75.0);
    let arorder = args.get("ar_order").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    crate::audio::remove_clicks(input, &output, window, overlap, arorder, threshold)
        .unwrap_or_else(|e| e)
}

fn execute_remove_clicks_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let window = args
        .get("window_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(55.0);
    let overlap = args
        .get("overlap_pct")
        .and_then(|v| v.as_f64())
        .unwrap_or(75.0);
    let arorder = args.get("ar_order").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    crate::audio::remove_clicks(input, output, window, overlap, arorder, threshold)
        .unwrap_or_else(|e| e)
}

fn execute_restore_clipping_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let window = args
        .get("window_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(55.0);
    let overlap = args
        .get("overlap_pct")
        .and_then(|v| v.as_f64())
        .unwrap_or(75.0);
    let arorder = args.get("ar_order").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    crate::audio::restore_clipping(input, &output, window, overlap, arorder, threshold)
        .unwrap_or_else(|e| e)
}

fn execute_restore_clipping_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let window = args
        .get("window_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(55.0);
    let overlap = args
        .get("overlap_pct")
        .and_then(|v| v.as_f64())
        .unwrap_or(75.0);
    let arorder = args.get("ar_order").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    crate::audio::restore_clipping(input, output, window, overlap, arorder, threshold)
        .unwrap_or_else(|e| e)
}

fn execute_remove_silence_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let start_periods = args
        .get("start_periods")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as u32;
    let start_threshold_db = args
        .get("start_threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-50.0);
    let stop_periods = args
        .get("stop_periods")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1) as i32;
    let stop_threshold_db = args
        .get("stop_threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-50.0);
    let stop_duration = args
        .get("stop_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    crate::audio::remove_silence(
        input,
        &output,
        start_periods,
        start_threshold_db,
        stop_periods,
        stop_threshold_db,
        stop_duration,
    )
    .unwrap_or_else(|e| e)
}

fn execute_remove_silence_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let start_periods = args
        .get("start_periods")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as u32;
    let start_threshold_db = args
        .get("start_threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-50.0);
    let stop_periods = args
        .get("stop_periods")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1) as i32;
    let stop_threshold_db = args
        .get("stop_threshold_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-50.0);
    let stop_duration = args
        .get("stop_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    crate::audio::remove_silence(
        input,
        output,
        start_periods,
        start_threshold_db,
        stop_periods,
        stop_threshold_db,
        stop_duration,
    )
    .unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 11 — Quality Metrics executor functions
// ============================================================================

fn execute_compare_ssim_claude(args: &Value) -> String {
    let reference = args["reference_file"].as_str().unwrap_or("");
    let distorted = args["distorted_file"].as_str().unwrap_or("");
    crate::core::compare_ssim(reference, distorted).unwrap_or_else(|e| e)
}

fn execute_compare_ssim_gemini(args: &HashMap<String, Value>) -> String {
    let reference = args
        .get("reference_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let distorted = args
        .get("distorted_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::core::compare_ssim(reference, distorted).unwrap_or_else(|e| e)
}

fn execute_compare_psnr_claude(args: &Value) -> String {
    let reference = args["reference_file"].as_str().unwrap_or("");
    let distorted = args["distorted_file"].as_str().unwrap_or("");
    crate::core::compare_psnr(reference, distorted).unwrap_or_else(|e| e)
}

fn execute_compare_psnr_gemini(args: &HashMap<String, Value>) -> String {
    let reference = args
        .get("reference_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let distorted = args
        .get("distorted_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::core::compare_psnr(reference, distorted).unwrap_or_else(|e| e)
}

fn execute_analyze_audio_stats_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let reset = args
        .get("reset_interval")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    crate::core::analyze_audio_stats(input, reset).unwrap_or_else(|e| e)
}

fn execute_analyze_audio_stats_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let reset = args
        .get("reset_interval")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    crate::core::analyze_audio_stats(input, reset).unwrap_or_else(|e| e)
}

fn execute_analyze_video_signal_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::core::analyze_video_signal(input).unwrap_or_else(|e| e)
}

fn execute_analyze_video_signal_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::core::analyze_video_signal(input).unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 12 — Geometric Transforms executor functions
// ============================================================================

fn execute_correct_perspective_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x0 = args.get("x0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y0 = args.get("y0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x3 = args.get("x3").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y3 = args.get("y3").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let interp = args
        .get("interpolation")
        .and_then(|v| v.as_str())
        .unwrap_or("linear");
    crate::visual::correct_perspective(input, &output, x0, y0, x1, y1, x2, y2, x3, y3, interp)
        .unwrap_or_else(|e| e)
}

fn execute_correct_perspective_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let x0 = args.get("x0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y0 = args.get("y0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x3 = args.get("x3").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y3 = args.get("y3").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let interp = args
        .get("interpolation")
        .and_then(|v| v.as_str())
        .unwrap_or("linear");
    crate::visual::correct_perspective(input, output, x0, y0, x1, y1, x2, y2, x3, y3, interp)
        .unwrap_or_else(|e| e)
}

fn execute_correct_lens_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let k1 = args["k1"].as_f64().unwrap_or(0.0);
    let k2 = args.get("k2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cx = args.get("center_x").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let cy = args.get("center_y").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let interp = args
        .get("interpolation")
        .and_then(|v| v.as_str())
        .unwrap_or("bilinear");
    crate::visual::correct_lens(input, &output, k1, k2, cx, cy, interp).unwrap_or_else(|e| e)
}

fn execute_correct_lens_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let k1 = args.get("k1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let k2 = args.get("k2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cx = args.get("center_x").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let cy = args.get("center_y").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let interp = args
        .get("interpolation")
        .and_then(|v| v.as_str())
        .unwrap_or("bilinear");
    crate::visual::correct_lens(input, output, k1, k2, cx, cy, interp).unwrap_or_else(|e| e)
}

fn execute_apply_shear_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shx = args.get("shear_x").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let shy = args.get("shear_y").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let fillcolor = args
        .get("fill_color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    let interp = args
        .get("interpolation")
        .and_then(|v| v.as_str())
        .unwrap_or("bilinear");
    crate::visual::apply_shear(input, &output, shx, shy, fillcolor, interp).unwrap_or_else(|e| e)
}

fn execute_apply_shear_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let shx = args.get("shear_x").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let shy = args.get("shear_y").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let fillcolor = args
        .get("fill_color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    let interp = args
        .get("interpolation")
        .and_then(|v| v.as_str())
        .unwrap_or("bilinear");
    crate::visual::apply_shear(input, output, shx, shy, fillcolor, interp).unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 13 — Temporal Frame Effects executor functions
// ============================================================================

fn execute_blend_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let blend_mode = args
        .get("blend_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("average");
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::blend_frames(input, &output, blend_mode, opacity).unwrap_or_else(|e| e)
}

fn execute_blend_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let blend_mode = args
        .get("blend_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("average");
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::blend_frames(input, output, blend_mode, opacity).unwrap_or_else(|e| e)
}

fn execute_temporal_median_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::temporal_median(input, &output, radius).unwrap_or_else(|e| e)
}

fn execute_temporal_median_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::temporal_median(input, output, radius).unwrap_or_else(|e| e)
}

fn execute_convert_framerate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let target_fps = args["target_fps"].as_f64().unwrap_or(30.0);
    let round = args
        .get("round_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("near");
    crate::visual::convert_framerate(input, &output, target_fps, round).unwrap_or_else(|e| e)
}

fn execute_convert_framerate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let target_fps = args
        .get("target_fps")
        .and_then(|v| v.as_f64())
        .unwrap_or(30.0);
    let round = args
        .get("round_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("near");
    crate::visual::convert_framerate(input, output, target_fps, round).unwrap_or_else(|e| e)
}

fn execute_tile_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let columns = args["columns"].as_u64().unwrap_or(4) as u32;
    let rows = args["rows"].as_u64().unwrap_or(3) as u32;
    let frame_gap = args.get("frame_gap").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    crate::visual::tile_frames(input, &output, columns, rows, frame_gap).unwrap_or_else(|e| e)
}

fn execute_tile_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let columns = args.get("columns").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let rows = args.get("rows").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let frame_gap = args.get("frame_gap").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    crate::visual::tile_frames(input, output, columns, rows, frame_gap).unwrap_or_else(|e| e)
}

// ============================================================================
// BATCH 14 — Spatial Audio executor functions
// ============================================================================

fn execute_adjust_stereo_width_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let balance = args.get("balance").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("lr>lr");
    crate::audio::adjust_stereo_width(input, &output, width, balance, mode).unwrap_or_else(|e| e)
}

fn execute_adjust_stereo_width_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let balance = args.get("balance").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("lr>lr");
    crate::audio::adjust_stereo_width(input, output, width, balance, mode).unwrap_or_else(|e| e)
}

fn execute_apply_stereo_widen_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let delay_ms = args
        .get("delay_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let feedback = args.get("feedback").and_then(|v| v.as_f64()).unwrap_or(0.3);
    let crossfeed = args
        .get("crossfeed")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.3);
    let drymix = args.get("drymix").and_then(|v| v.as_f64()).unwrap_or(0.8);
    crate::audio::apply_stereo_widen(input, &output, delay_ms, feedback, crossfeed, drymix)
        .unwrap_or_else(|e| e)
}

fn execute_apply_stereo_widen_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let delay_ms = args
        .get("delay_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let feedback = args.get("feedback").and_then(|v| v.as_f64()).unwrap_or(0.3);
    let crossfeed = args
        .get("crossfeed")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.3);
    let drymix = args.get("drymix").and_then(|v| v.as_f64()).unwrap_or(0.8);
    crate::audio::apply_stereo_widen(input, output, delay_ms, feedback, crossfeed, drymix)
        .unwrap_or_else(|e| e)
}

fn execute_mix_audio_channels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let layout = args["channel_layout"].as_str().unwrap_or("stereo");
    let mix_str = args["channel_mix"].as_str().unwrap_or("c0=c0|c1=c1");
    let exprs: Vec<String> = mix_str.split('|').map(|s| s.to_string()).collect();
    crate::audio::mix_audio_channels(input, &output, layout, &exprs).unwrap_or_else(|e| e)
}

fn execute_mix_audio_channels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let layout = args
        .get("channel_layout")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    let mix_str = args
        .get("channel_mix")
        .and_then(|v| v.as_str())
        .unwrap_or("c0=c0|c1=c1");
    let exprs: Vec<String> = mix_str.split('|').map(|s| s.to_string()).collect();
    crate::audio::mix_audio_channels(input, output, layout, &exprs).unwrap_or_else(|e| e)
}

// ============================================================================
// PHASE D — Professional Finishing executor functions
// ============================================================================

fn execute_adjust_color_temperature_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let temperature = args
        .get("temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(6500.0);
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::adjust_color_temperature(input, &output, temperature, mix).unwrap_or_else(|e| e)
}

fn execute_adjust_color_temperature_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let temperature = args
        .get("temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(6500.0);
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::adjust_color_temperature(input, &output, temperature, mix).unwrap_or_else(|e| e)
}

fn execute_adjust_vibrance_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let rbal = args
        .get("red_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let gbal = args
        .get("green_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let bbal = args
        .get("blue_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::adjust_vibrance(input, &output, intensity, rbal, gbal, bbal)
        .unwrap_or_else(|e| e)
}

fn execute_adjust_vibrance_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let rbal = args
        .get("red_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let gbal = args
        .get("green_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let bbal = args
        .get("blue_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::visual::adjust_vibrance(input, &output, intensity, rbal, gbal, bbal)
        .unwrap_or_else(|e| e)
}

fn execute_remove_flicker_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("am");
    crate::visual::remove_flicker(input, &output, size, mode).unwrap_or_else(|e| e)
}

fn execute_remove_flicker_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("am");
    crate::visual::remove_flicker(input, &output, size, mode).unwrap_or_else(|e| e)
}

fn execute_denoise_video_bm3d_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let block_size = args
        .get("block_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(16) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("basic");
    crate::visual::denoise_video_bm3d(input, &output, sigma, block_size, mode).unwrap_or_else(|e| e)
}

fn execute_denoise_video_bm3d_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let block_size = args
        .get("block_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(16) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("basic");
    crate::visual::denoise_video_bm3d(input, &output, sigma, block_size, mode).unwrap_or_else(|e| e)
}

fn execute_deshake_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let w = args.get("w").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let h = args.get("h").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let rx = args.get("rx").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    let ry = args.get("ry").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    crate::transform::deshake_video(input, &output, x, y, w, h, rx, ry).unwrap_or_else(|e| e)
}

fn execute_deshake_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let w = args.get("w").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let h = args.get("h").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let rx = args.get("rx").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    let ry = args.get("ry").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    crate::transform::deshake_video(input, &output, x, y, w, h, rx, ry).unwrap_or_else(|e| e)
}

fn execute_measure_lufs_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let target = args
        .get("target_lufs")
        .and_then(|v| v.as_f64())
        .unwrap_or(-23.0);
    crate::audio::measure_lufs(input, target).unwrap_or_else(|e| e)
}

fn execute_measure_lufs_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let target = args
        .get("target_lufs")
        .and_then(|v| v.as_f64())
        .unwrap_or(-23.0);
    crate::audio::measure_lufs(input, target).unwrap_or_else(|e| e)
}

fn execute_parametric_eq_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let params = args["eq_params"].as_str().unwrap_or("");
    crate::audio::parametric_eq(input, &output, params).unwrap_or_else(|e| e)
}

fn execute_parametric_eq_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let params = args.get("eq_params").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::parametric_eq(input, &output, params).unwrap_or_else(|e| e)
}

fn execute_audio_limiter_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let limit = args
        .get("limit_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    let attack = args
        .get("attack_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let release = args
        .get("release_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(50.0);
    let asc = args
        .get("auto_sc")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::audio_limiter(input, &output, limit, attack, release, asc).unwrap_or_else(|e| e)
}

fn execute_audio_limiter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let limit = args
        .get("limit_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    let attack = args
        .get("attack_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let release = args
        .get("release_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(50.0);
    let asc = args
        .get("auto_sc")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::audio_limiter(input, &output, limit, attack, release, asc).unwrap_or_else(|e| e)
}

fn execute_reduce_sibilance_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let split = args
        .get("split_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(8500.0);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("split");
    crate::audio::reduce_sibilance(input, &output, split, threshold, mode).unwrap_or_else(|e| e)
}

fn execute_reduce_sibilance_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let split = args
        .get("split_hz")
        .and_then(|v| v.as_f64())
        .unwrap_or(8500.0);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("split");
    crate::audio::reduce_sibilance(input, &output, split, threshold, mode).unwrap_or_else(|e| e)
}

fn execute_denoise_speech_rnn_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args
        .get("model_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::denoise_speech_rnn(input, &output, model, mix).unwrap_or_else(|e| e)
}

fn execute_denoise_speech_rnn_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args
        .get("model_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::denoise_speech_rnn(input, &output, model, mix).unwrap_or_else(|e| e)
}

// ============================================================================
// PHASE E executor functions
// ============================================================================

fn execute_analyze_vectorscope_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("color");
    crate::visual::analyze_vectorscope(input, &output, mode).unwrap_or_else(|e| e)
}

fn execute_analyze_vectorscope_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("color");
    crate::visual::analyze_vectorscope(input, &output, mode).unwrap_or_else(|e| e)
}

fn execute_analyze_waveform_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("row");
    let filter_type = args
        .get("filter_type")
        .and_then(|v| v.as_str())
        .unwrap_or("lowpass");
    crate::visual::analyze_waveform(input, &output, mode, filter_type).unwrap_or_else(|e| e)
}

fn execute_analyze_waveform_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("row");
    let filter_type = args
        .get("filter_type")
        .and_then(|v| v.as_str())
        .unwrap_or("lowpass");
    crate::visual::analyze_waveform(input, &output, mode, filter_type).unwrap_or_else(|e| e)
}

fn execute_draw_grid_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let thickness = args.get("thickness").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white@0.5");
    crate::visual::draw_grid(input, &output, width, height, thickness, color).unwrap_or_else(|e| e)
}

fn execute_draw_grid_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let thickness = args.get("thickness").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white@0.5");
    crate::visual::draw_grid(input, &output, width, height, thickness, color).unwrap_or_else(|e| e)
}

fn execute_grid_stack_videos_claude(args: &Value) -> String {
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let layout = args.get("layout").and_then(|v| v.as_str()).unwrap_or("");
    let files: Vec<String> = if let Some(arr) = args.get("input_files").and_then(|v| v.as_array()) {
        arr.iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.to_string())
            .collect()
    } else if let Some(s) = args.get("input_files").and_then(|v| v.as_str()) {
        s.split(',').map(|s| s.trim().to_string()).collect()
    } else {
        return "❌ No input files provided for grid_stack_videos".to_string();
    };
    crate::visual::grid_stack_videos(&files, &output, layout).unwrap_or_else(|e| e)
}

fn execute_grid_stack_videos_gemini(args: &HashMap<String, Value>) -> String {
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let layout = args.get("layout").and_then(|v| v.as_str()).unwrap_or("");
    let files: Vec<String> = if let Some(s) = args.get("input_files").and_then(|v| v.as_str()) {
        s.split(',').map(|s| s.trim().to_string()).collect()
    } else {
        return "❌ No input files provided for grid_stack_videos".to_string();
    };
    crate::visual::grid_stack_videos(&files, &output, layout).unwrap_or_else(|e| e)
}

fn execute_luma_key_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let tolerance = args
        .get("tolerance")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let softness = args.get("softness").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::luma_key(input, &output, threshold, tolerance, softness).unwrap_or_else(|e| e)
}

fn execute_luma_key_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let tolerance = args
        .get("tolerance")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let softness = args.get("softness").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::luma_key(input, &output, threshold, tolerance, softness).unwrap_or_else(|e| e)
}

fn execute_render_binaural_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hrir_type = args
        .get("hrir_type")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    crate::audio::render_binaural(input, &output, hrir_type).unwrap_or_else(|e| e)
}

fn execute_render_binaural_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hrir_type = args
        .get("hrir_type")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    crate::audio::render_binaural(input, &output, hrir_type).unwrap_or_else(|e| e)
}

fn execute_add_vibrato_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let depth = args.get("depth").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::add_vibrato(input, &output, frequency, depth).unwrap_or_else(|e| e)
}

fn execute_add_vibrato_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let depth = args.get("depth").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::add_vibrato(input, &output, frequency, depth).unwrap_or_else(|e| e)
}

fn execute_add_tremolo_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let depth = args.get("depth").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::add_tremolo(input, &output, frequency, depth).unwrap_or_else(|e| e)
}

fn execute_add_tremolo_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let depth = args.get("depth").and_then(|v| v.as_f64()).unwrap_or(0.5);
    crate::audio::add_tremolo(input, &output, frequency, depth).unwrap_or_else(|e| e)
}

fn execute_add_flanger_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let delay = args.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let depth = args.get("depth").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let speed = args.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let shape = args
        .get("shape")
        .and_then(|v| v.as_str())
        .unwrap_or("sinusoidal");
    crate::audio::add_flanger(input, &output, delay, depth, speed, shape).unwrap_or_else(|e| e)
}

fn execute_add_flanger_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let delay = args.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let depth = args.get("depth").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let speed = args.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let shape = args
        .get("shape")
        .and_then(|v| v.as_str())
        .unwrap_or("sinusoidal");
    crate::audio::add_flanger(input, &output, delay, depth, speed, shape).unwrap_or_else(|e| e)
}

fn execute_denoise_audio_nlm_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args
        .get("strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0001);
    let patch_size = args
        .get("patch_size")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.002);
    let research_size = args
        .get("research_size")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.002);
    crate::audio::denoise_audio_nlm(input, &output, strength, patch_size, research_size)
        .unwrap_or_else(|e| e)
}

fn execute_denoise_audio_nlm_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args
        .get("strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0001);
    let patch_size = args
        .get("patch_size")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.002);
    let research_size = args
        .get("research_size")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.002);
    crate::audio::denoise_audio_nlm(input, &output, strength, patch_size, research_size)
        .unwrap_or_else(|e| e)
}

// ============================================================================
// PHASE F executor functions
// ============================================================================

fn execute_displace_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let xmap = args["xmap_file"].as_str().unwrap_or("");
    let ymap = args["ymap_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let edge = args.get("edge").and_then(|v| v.as_str()).unwrap_or("smear");
    crate::visual::displace_video(input, xmap, ymap, &output, edge).unwrap_or_else(|e| e)
}

fn execute_displace_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let xmap = args.get("xmap_file").and_then(|v| v.as_str()).unwrap_or("");
    let ymap = args.get("ymap_file").and_then(|v| v.as_str()).unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let edge = args.get("edge").and_then(|v| v.as_str()).unwrap_or("smear");
    crate::visual::displace_video(input, xmap, ymap, &output, edge).unwrap_or_else(|e| e)
}

fn execute_decimate_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cycle = args.get("cycle").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let dupthresh = args
        .get("dupthresh")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.1);
    let scthresh = args
        .get("scthresh")
        .and_then(|v| v.as_f64())
        .unwrap_or(15.0);
    crate::visual::decimate_frames(input, &output, cycle, dupthresh, scthresh).unwrap_or_else(|e| e)
}

fn execute_decimate_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cycle = args.get("cycle").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let dupthresh = args
        .get("dupthresh")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.1);
    let scthresh = args
        .get("scthresh")
        .and_then(|v| v.as_f64())
        .unwrap_or(15.0);
    crate::visual::decimate_frames(input, &output, cycle, dupthresh, scthresh).unwrap_or_else(|e| e)
}

fn execute_denoise_video_owden_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma = args
        .get("luma_strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let chroma = args
        .get("chroma_strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    crate::visual::denoise_video_owden(input, &output, luma, chroma).unwrap_or_else(|e| e)
}

fn execute_denoise_video_owden_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma = args
        .get("luma_strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let chroma = args
        .get("chroma_strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    crate::visual::denoise_video_owden(input, &output, luma, chroma).unwrap_or_else(|e| e)
}

fn execute_despill_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let spill_type = args
        .get("spill_type")
        .and_then(|v| v.as_str())
        .unwrap_or("green");
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let expand = args.get("expand").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::despill_video(input, &output, spill_type, mix, expand).unwrap_or_else(|e| e)
}

fn execute_despill_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let spill_type = args
        .get("spill_type")
        .and_then(|v| v.as_str())
        .unwrap_or("green");
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let expand = args.get("expand").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::despill_video(input, &output, spill_type, mix, expand).unwrap_or_else(|e| e)
}

fn execute_remap_pixels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let xmap = args["xmap_file"].as_str().unwrap_or("");
    let ymap = args["ymap_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fill = args.get("fill").and_then(|v| v.as_str()).unwrap_or("black");
    crate::visual::remap_pixels(input, xmap, ymap, &output, fill).unwrap_or_else(|e| e)
}

fn execute_remap_pixels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let xmap = args.get("xmap_file").and_then(|v| v.as_str()).unwrap_or("");
    let ymap = args.get("ymap_file").and_then(|v| v.as_str()).unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fill = args.get("fill").and_then(|v| v.as_str()).unwrap_or("black");
    crate::visual::remap_pixels(input, xmap, ymap, &output, fill).unwrap_or_else(|e| e)
}

fn execute_adjust_exposure_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let exposure = args.get("exposure").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let black = args.get("black").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::adjust_exposure(input, &output, exposure, black).unwrap_or_else(|e| e)
}

fn execute_adjust_exposure_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let exposure = args.get("exposure").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let black = args.get("black").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::adjust_exposure(input, &output, exposure, black).unwrap_or_else(|e| e)
}

fn execute_measure_vmaf_claude(args: &Value) -> String {
    let distorted = args["distorted_file"].as_str().unwrap_or("");
    let reference = args["reference_file"].as_str().unwrap_or("");
    let model = args
        .get("model_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::measure_vmaf(distorted, reference, model).unwrap_or_else(|e| e)
}

fn execute_measure_vmaf_gemini(args: &HashMap<String, Value>) -> String {
    let distorted = args
        .get("distorted_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let reference = args
        .get("reference_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let model = args
        .get("model_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::measure_vmaf(distorted, reference, model).unwrap_or_else(|e| e)
}

fn execute_shift_audio_frequency_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shift = args["shift"].as_f64().unwrap_or(0.0);
    crate::audio::shift_audio_frequency(input, &output, shift).unwrap_or_else(|e| e)
}

fn execute_shift_audio_frequency_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shift = args.get("shift").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::shift_audio_frequency(input, &output, shift).unwrap_or_else(|e| e)
}

fn execute_apply_audio_pulsator_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hz = args.get("hz").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let amount = args.get("amount").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let offset_l = args.get("offset_l").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let offset_r = args.get("offset_r").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("sine");
    crate::audio::apply_audio_pulsator(input, &output, hz, amount, offset_l, offset_r, mode)
        .unwrap_or_else(|e| e)
}

fn execute_apply_audio_pulsator_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hz = args.get("hz").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let amount = args.get("amount").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let offset_l = args.get("offset_l").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let offset_r = args.get("offset_r").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("sine");
    crate::audio::apply_audio_pulsator(input, &output, hz, amount, offset_l, offset_r, mode)
        .unwrap_or_else(|e| e)
}

fn execute_enhance_dialogue_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let original = args.get("original").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let expand = args.get("expand").and_then(|v| v.as_f64()).unwrap_or(2.0);
    crate::audio::enhance_dialogue(input, &output, original, expand).unwrap_or_else(|e| e)
}

fn execute_enhance_dialogue_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let original = args.get("original").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let expand = args.get("expand").and_then(|v| v.as_f64()).unwrap_or(2.0);
    crate::audio::enhance_dialogue(input, &output, original, expand).unwrap_or_else(|e| e)
}

fn execute_split_audio_channels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let layout = args
        .get("channel_layout")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    let channel = args.get("channel").and_then(|v| v.as_str()).unwrap_or("FL");
    crate::audio::split_audio_channels(input, &output, layout, channel).unwrap_or_else(|e| e)
}

fn execute_split_audio_channels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let layout = args
        .get("channel_layout")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    let channel = args.get("channel").and_then(|v| v.as_str()).unwrap_or("FL");
    crate::audio::split_audio_channels(input, &output, layout, channel).unwrap_or_else(|e| e)
}

fn execute_map_audio_channels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let map = args
        .get("channel_map")
        .and_then(|v| v.as_str())
        .unwrap_or("FL-FL|FR-FR");
    let layout = args
        .get("channel_layout")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    crate::audio::map_audio_channels(input, &output, map, layout).unwrap_or_else(|e| e)
}

fn execute_map_audio_channels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let map = args
        .get("channel_map")
        .and_then(|v| v.as_str())
        .unwrap_or("FL-FL|FR-FR");
    let layout = args
        .get("channel_layout")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    crate::audio::map_audio_channels(input, &output, map, layout).unwrap_or_else(|e| e)
}

fn execute_merge_audio_inputs_claude(args: &Value) -> String {
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let files: Vec<String> = if let Some(arr) = args.get("input_files").and_then(|v| v.as_array()) {
        arr.iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.to_string())
            .collect()
    } else if let Some(s) = args.get("input_files").and_then(|v| v.as_str()) {
        s.split(',').map(|s| s.trim().to_string()).collect()
    } else {
        return "❌ No input files provided for merge_audio_inputs".to_string();
    };
    crate::audio::merge_audio_inputs(&files, &output).unwrap_or_else(|e| e)
}

fn execute_merge_audio_inputs_gemini(args: &HashMap<String, Value>) -> String {
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let files: Vec<String> = if let Some(s) = args.get("input_files").and_then(|v| v.as_str()) {
        s.split(',').map(|s| s.trim().to_string()).collect()
    } else {
        return "❌ No input files provided for merge_audio_inputs".to_string();
    };
    crate::audio::merge_audio_inputs(&files, &output).unwrap_or_else(|e| e)
}

fn execute_apply_crossfeed_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let slope = args.get("slope").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::apply_crossfeed(input, &output, strength, slope, level_in, level_out)
        .unwrap_or_else(|e| e)
}

fn execute_apply_crossfeed_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let slope = args.get("slope").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::apply_crossfeed(input, &output, strength, slope, level_in, level_out)
        .unwrap_or_else(|e| e)
}

fn execute_apply_extrastereo_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let multiplier = args
        .get("multiplier")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.5);
    let clipping = args
        .get("clipping")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::apply_extrastereo(input, &output, multiplier, clipping).unwrap_or_else(|e| e)
}

fn execute_apply_extrastereo_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let multiplier = args
        .get("multiplier")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.5);
    let clipping = args
        .get("clipping")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::apply_extrastereo(input, &output, multiplier, clipping).unwrap_or_else(|e| e)
}

fn execute_apply_firequalizer_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let gain_entry = args["gain_entry"]
        .as_str()
        .unwrap_or("entry(0,0);entry(22050,0)");
    crate::audio::apply_firequalizer(input, &output, gain_entry).unwrap_or_else(|e| e)
}

fn execute_apply_firequalizer_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let gain_entry = args
        .get("gain_entry")
        .and_then(|v| v.as_str())
        .unwrap_or("entry(0,0);entry(22050,0)");
    crate::audio::apply_firequalizer(input, &output, gain_entry).unwrap_or_else(|e| e)
}

fn execute_apply_biquad_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let b0 = args.get("b0").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let b1 = args.get("b1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let b2 = args.get("b2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let a0 = args.get("a0").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let a1 = args.get("a1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let a2 = args.get("a2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::apply_biquad(input, &output, b0, b1, b2, a0, a1, a2).unwrap_or_else(|e| e)
}

fn execute_apply_biquad_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let b0 = args.get("b0").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let b1 = args.get("b1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let b2 = args.get("b2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let a0 = args.get("a0").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let a1 = args.get("a1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let a2 = args.get("a2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::apply_biquad(input, &output, b0, b1, b2, a0, a1, a2).unwrap_or_else(|e| e)
}

fn execute_filter_bandpass_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(200.0);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("h");
    crate::audio::filter_bandpass(input, &output, frequency, width, width_type)
        .unwrap_or_else(|e| e)
}

fn execute_filter_bandpass_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(200.0);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("h");
    crate::audio::filter_bandpass(input, &output, frequency, width, width_type)
        .unwrap_or_else(|e| e)
}

fn execute_filter_bandreject_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(200.0);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("h");
    crate::audio::filter_bandreject(input, &output, frequency, width, width_type)
        .unwrap_or_else(|e| e)
}

fn execute_filter_bandreject_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(200.0);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("h");
    crate::audio::filter_bandreject(input, &output, frequency, width, width_type)
        .unwrap_or_else(|e| e)
}

fn execute_boost_sub_bass_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let dry = args.get("dry").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let wet = args.get("wet").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let freq = args.get("freq").and_then(|v| v.as_f64()).unwrap_or(20.0);
    let decay = args.get("decay").and_then(|v| v.as_f64()).unwrap_or(0.7);
    crate::audio::boost_sub_bass(input, &output, dry, wet, freq, decay).unwrap_or_else(|e| e)
}

fn execute_boost_sub_bass_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let dry = args.get("dry").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let wet = args.get("wet").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let freq = args.get("freq").and_then(|v| v.as_f64()).unwrap_or(20.0);
    let decay = args.get("decay").and_then(|v| v.as_f64()).unwrap_or(0.7);
    crate::audio::boost_sub_bass(input, &output, dry, wet, freq, decay).unwrap_or_else(|e| e)
}

// ================================================================
// PHASE G — AI/ML Filters
// ================================================================

fn execute_detect_objects_dnn_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args["model"].as_str().unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    let confidence = args
        .get("confidence")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let labels = args.get("labels").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::detect_objects_dnn(input, &output, model, backend, confidence, labels)
        .unwrap_or_else(|e| e)
}

fn execute_detect_objects_dnn_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    let confidence = args
        .get("confidence")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let labels = args.get("labels").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::detect_objects_dnn(input, &output, model, backend, confidence, labels)
        .unwrap_or_else(|e| e)
}

fn execute_classify_frames_dnn_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args["model"].as_str().unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    let labels = args.get("labels").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::classify_frames_dnn(input, &output, model, backend, labels).unwrap_or_else(|e| e)
}

fn execute_classify_frames_dnn_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    let labels = args.get("labels").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::classify_frames_dnn(input, &output, model, backend, labels).unwrap_or_else(|e| e)
}

fn execute_upscale_super_resolution_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let scale_factor = args
        .get("scale_factor")
        .and_then(|v| v.as_u64())
        .unwrap_or(2) as u32;
    let model = args.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    crate::visual::upscale_super_resolution(input, &output, scale_factor, model, backend)
        .unwrap_or_else(|e| e)
}

fn execute_upscale_super_resolution_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let scale_factor = args
        .get("scale_factor")
        .and_then(|v| v.as_u64())
        .unwrap_or(2) as u32;
    let model = args.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    crate::visual::upscale_super_resolution(input, &output, scale_factor, model, backend)
        .unwrap_or_else(|e| e)
}

fn execute_remove_rain_ai_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args["model"].as_str().unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    crate::visual::remove_rain_ai(input, &output, model, backend).unwrap_or_else(|e| e)
}

fn execute_remove_rain_ai_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let model = args.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let backend = args
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    crate::visual::remove_rain_ai(input, &output, model, backend).unwrap_or_else(|e| e)
}

fn execute_detect_frozen_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let noise_db = args
        .get("noise_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-60.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(2.0);
    crate::visual::detect_frozen_frames(input, noise_db, duration).unwrap_or_else(|e| e)
}

fn execute_detect_frozen_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let noise_db = args
        .get("noise_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-60.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(2.0);
    crate::visual::detect_frozen_frames(input, noise_db, duration).unwrap_or_else(|e| e)
}

fn execute_apply_edgedetect_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let low = args.get("low").and_then(|v| v.as_f64()).unwrap_or(0.0625);
    let high = args.get("high").and_then(|v| v.as_f64()).unwrap_or(0.1875);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("wires");
    crate::visual::apply_edgedetect(input, &output, low, high, mode).unwrap_or_else(|e| e)
}

fn execute_apply_edgedetect_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let low = args.get("low").and_then(|v| v.as_f64()).unwrap_or(0.0625);
    let high = args.get("high").and_then(|v| v.as_f64()).unwrap_or(0.1875);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("wires");
    crate::visual::apply_edgedetect(input, &output, low, high, mode).unwrap_or_else(|e| e)
}

// ================================================================
// PHASE H — Codec / Format Depth
// ================================================================

fn execute_encode_vp9_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(31) as u32;
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    let speed = args.get("speed").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let threads = args.get("threads").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    crate::core::encode_vp9(input, &output, crf, bitrate, speed, threads).unwrap_or_else(|e| e)
}

fn execute_encode_vp9_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(31) as u32;
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    let speed = args.get("speed").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let threads = args.get("threads").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    crate::core::encode_vp9(input, &output, crf, bitrate, speed, threads).unwrap_or_else(|e| e)
}

fn execute_encode_av1_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
    let speed = args.get("speed").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let threads = args.get("threads").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let encoder = args.get("encoder").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_av1(input, &output, crf, speed, threads, encoder).unwrap_or_else(|e| e)
}

fn execute_encode_av1_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
    let speed = args.get("speed").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let threads = args.get("threads").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let encoder = args.get("encoder").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_av1(input, &output, crf, speed, threads, encoder).unwrap_or_else(|e| e)
}

fn execute_encode_hevc_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(28) as u32;
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let tune = args.get("tune").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_hevc(input, &output, crf, preset, tune).unwrap_or_else(|e| e)
}

fn execute_encode_hevc_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(28) as u32;
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let tune = args.get("tune").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_hevc(input, &output, crf, preset, tune).unwrap_or_else(|e| e)
}

fn execute_encode_opus_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let bitrate_kbps = args
        .get("bitrate_kbps")
        .and_then(|v| v.as_u64())
        .unwrap_or(128) as u32;
    let vbr_str = args.get("vbr").and_then(|v| v.as_str()).unwrap_or("true");
    let vbr = vbr_str != "false";
    let compression = args
        .get("compression")
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as u32;
    crate::core::encode_opus(input, &output, bitrate_kbps, vbr, compression).unwrap_or_else(|e| e)
}

fn execute_encode_opus_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let bitrate_kbps = args
        .get("bitrate_kbps")
        .and_then(|v| v.as_u64())
        .unwrap_or(128) as u32;
    let vbr_str = args.get("vbr").and_then(|v| v.as_str()).unwrap_or("true");
    let vbr = vbr_str != "false";
    let compression = args
        .get("compression")
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as u32;
    crate::core::encode_opus(input, &output, bitrate_kbps, vbr, compression).unwrap_or_else(|e| e)
}

fn execute_encode_hdr10_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(22) as u32;
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let master_display = args
        .get("master_display")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let max_cll = args.get("max_cll").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_hdr10(input, &output, crf, preset, master_display, max_cll)
        .unwrap_or_else(|e| e)
}

fn execute_encode_hdr10_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(22) as u32;
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let master_display = args
        .get("master_display")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let max_cll = args.get("max_cll").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_hdr10(input, &output, crf, preset, master_display, max_cll)
        .unwrap_or_else(|e| e)
}

fn execute_encode_nvenc_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    let cq = args.get("cq").and_then(|v| v.as_u64()).unwrap_or(23) as u32;
    crate::core::encode_nvenc(input, &output, codec, preset, bitrate, cq).unwrap_or_else(|e| e)
}

fn execute_encode_nvenc_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    let cq = args.get("cq").and_then(|v| v.as_u64()).unwrap_or(23) as u32;
    crate::core::encode_nvenc(input, &output, codec, preset, bitrate, cq).unwrap_or_else(|e| e)
}

fn execute_encode_vaapi_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(23) as u32;
    let profile = args.get("profile").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_vaapi(input, &output, codec, quality, profile).unwrap_or_else(|e| e)
}

fn execute_encode_vaapi_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(23) as u32;
    let profile = args.get("profile").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_vaapi(input, &output, codec, quality, profile).unwrap_or_else(|e| e)
}

fn execute_encode_qsv_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_qsv(input, &output, codec, preset, bitrate).unwrap_or_else(|e| e)
}

fn execute_encode_qsv_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    let preset = args.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_qsv(input, &output, codec, preset, bitrate).unwrap_or_else(|e| e)
}

fn execute_encode_prores_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let profile = args.get("profile").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let vendor = args.get("vendor").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_prores(input, &output, profile, vendor).unwrap_or_else(|e| e)
}

fn execute_encode_prores_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let profile = args.get("profile").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let vendor = args.get("vendor").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_prores(input, &output, profile, vendor).unwrap_or_else(|e| e)
}

fn execute_encode_dnxhd_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let profile = args.get("profile").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_dnxhd(input, &output, profile).unwrap_or_else(|e| e)
}

fn execute_encode_dnxhd_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let profile = args.get("profile").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_dnxhd(input, &output, profile).unwrap_or_else(|e| e)
}

fn execute_encode_gif_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(15.0);
    let scale = args.get("scale").and_then(|v| v.as_u64()).unwrap_or(480) as u32;
    let loop_count = args.get("loop_count").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::core::encode_gif(input, &output, fps, scale, loop_count).unwrap_or_else(|e| e)
}

fn execute_encode_gif_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(15.0);
    let scale = args.get("scale").and_then(|v| v.as_u64()).unwrap_or(480) as u32;
    let loop_count = args.get("loop_count").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::core::encode_gif(input, &output, fps, scale, loop_count).unwrap_or_else(|e| e)
}

fn execute_encode_webm_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let video_codec = args
        .get("video_codec")
        .and_then(|v| v.as_str())
        .unwrap_or("vp8");
    let audio_codec = args
        .get("audio_codec")
        .and_then(|v| v.as_str())
        .unwrap_or("vorbis");
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_webm(input, &output, video_codec, audio_codec, crf, bitrate)
        .unwrap_or_else(|e| e)
}

fn execute_encode_webm_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let video_codec = args
        .get("video_codec")
        .and_then(|v| v.as_str())
        .unwrap_or("vp8");
    let audio_codec = args
        .get("audio_codec")
        .and_then(|v| v.as_str())
        .unwrap_or("vorbis");
    let crf = args.get("crf").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let bitrate = args.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");
    crate::core::encode_webm(input, &output, video_codec, audio_codec, crf, bitrate)
        .unwrap_or_else(|e| e)
}

// ================================================================
// PHASE I — Long-tail sweep, Batch 1
// ================================================================

fn execute_zoom_pan_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let zoom = args.get("zoom").and_then(|v| v.as_f64()).unwrap_or(1.5);
    let x_expr = args.get("x_expr").and_then(|v| v.as_str()).unwrap_or("");
    let y_expr = args.get("y_expr").and_then(|v| v.as_str()).unwrap_or("");
    let duration_frames = args
        .get("duration_frames")
        .and_then(|v| v.as_u64())
        .unwrap_or(125) as u32;
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(25.0);
    crate::visual::zoom_pan(input, &output, zoom, x_expr, y_expr, duration_frames, fps)
        .unwrap_or_else(|e| e)
}

fn execute_zoom_pan_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let zoom = args.get("zoom").and_then(|v| v.as_f64()).unwrap_or(1.5);
    let x_expr = args.get("x_expr").and_then(|v| v.as_str()).unwrap_or("");
    let y_expr = args.get("y_expr").and_then(|v| v.as_str()).unwrap_or("");
    let duration_frames = args
        .get("duration_frames")
        .and_then(|v| v.as_u64())
        .unwrap_or(125) as u32;
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(25.0);
    crate::visual::zoom_pan(input, &output, zoom, x_expr, y_expr, duration_frames, fps)
        .unwrap_or_else(|e| e)
}

fn execute_chromatic_aberration_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rh = args.get("rh").and_then(|v| v.as_i64()).unwrap_or(5) as i32;
    let rv = args.get("rv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let bh = args.get("bh").and_then(|v| v.as_i64()).unwrap_or(-5) as i32;
    let bv = args.get("bv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::visual::chromatic_aberration(input, &output, rh, rv, bh, bv).unwrap_or_else(|e| e)
}

fn execute_chromatic_aberration_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rh = args.get("rh").and_then(|v| v.as_i64()).unwrap_or(5) as i32;
    let rv = args.get("rv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let bh = args.get("bh").and_then(|v| v.as_i64()).unwrap_or(-5) as i32;
    let bv = args.get("bv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::visual::chromatic_aberration(input, &output, rh, rv, bh, bv).unwrap_or_else(|e| e)
}

fn execute_temporal_blend_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("average");
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::temporal_blend(input, &output, mode, opacity).unwrap_or_else(|e| e)
}

fn execute_temporal_blend_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("average");
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::temporal_blend(input, &output, mode, opacity).unwrap_or_else(|e| e)
}

fn execute_motion_interpolate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let target_fps = args
        .get("target_fps")
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    let mi_mode = args
        .get("mi_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("mci");
    crate::visual::motion_interpolate(input, &output, target_fps, mi_mode).unwrap_or_else(|e| e)
}

fn execute_motion_interpolate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let target_fps = args
        .get("target_fps")
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    let mi_mode = args
        .get("mi_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("mci");
    crate::visual::motion_interpolate(input, &output, target_fps, mi_mode).unwrap_or_else(|e| e)
}

fn execute_correct_lens_simple_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let k1 = args.get("k1").and_then(|v| v.as_f64()).unwrap_or(-0.1);
    let k2 = args.get("k2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::correct_lens_simple(input, &output, k1, k2).unwrap_or_else(|e| e)
}

fn execute_correct_lens_simple_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let k1 = args.get("k1").and_then(|v| v.as_f64()).unwrap_or(-0.1);
    let k2 = args.get("k2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::correct_lens_simple(input, &output, k1, k2).unwrap_or_else(|e| e)
}

fn execute_deinterlace_yadif_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let parity = args.get("parity").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    crate::visual::deinterlace_yadif(input, &output, mode, parity).unwrap_or_else(|e| e)
}

fn execute_deinterlace_yadif_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let parity = args.get("parity").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    crate::visual::deinterlace_yadif(input, &output, mode, parity).unwrap_or_else(|e| e)
}

fn execute_correct_perspective_linear_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x0 = args.get("x0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y0 = args.get("y0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(1920.0);
    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(1080.0);
    let x3 = args.get("x3").and_then(|v| v.as_f64()).unwrap_or(1920.0);
    let y3 = args.get("y3").and_then(|v| v.as_f64()).unwrap_or(1080.0);
    crate::visual::correct_perspective_linear(input, &output, x0, y0, x1, y1, x2, y2, x3, y3)
        .unwrap_or_else(|e| e)
}

fn execute_correct_perspective_linear_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x0 = args.get("x0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y0 = args.get("y0").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(1920.0);
    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(1080.0);
    let x3 = args.get("x3").and_then(|v| v.as_f64()).unwrap_or(1920.0);
    let y3 = args.get("y3").and_then(|v| v.as_f64()).unwrap_or(1080.0);
    crate::visual::correct_perspective_linear(input, &output, x0, y0, x1, y1, x2, y2, x3, y3)
        .unwrap_or_else(|e| e)
}

fn execute_colorize_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(210.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let lightness = args
        .get("lightness")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::colorize_video(input, &output, hue, saturation, lightness).unwrap_or_else(|e| e)
}

fn execute_colorize_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(210.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let lightness = args
        .get("lightness")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::colorize_video(input, &output, hue, saturation, lightness).unwrap_or_else(|e| e)
}

fn execute_denoise_hqdn3d_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let ls = args
        .get("luma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let cs = args
        .get("chroma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let lt = args.get("luma_tmp").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let ct = args
        .get("chroma_tmp")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::denoise_hqdn3d(input, &output, ls, cs, lt, ct).unwrap_or_else(|e| e)
}

fn execute_denoise_hqdn3d_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let ls = args
        .get("luma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let cs = args
        .get("chroma_spatial")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let lt = args.get("luma_tmp").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let ct = args
        .get("chroma_tmp")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::denoise_hqdn3d(input, &output, ls, cs, lt, ct).unwrap_or_else(|e| e)
}

fn execute_add_echo_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let in_gain = args.get("in_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let out_gain = args.get("out_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let delays = args.get("delays").and_then(|v| v.as_str()).unwrap_or("");
    let decays = args.get("decays").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::add_echo(input, &output, in_gain, out_gain, delays, decays).unwrap_or_else(|e| e)
}

fn execute_add_echo_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let in_gain = args.get("in_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let out_gain = args.get("out_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let delays = args.get("delays").and_then(|v| v.as_str()).unwrap_or("");
    let decays = args.get("decays").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::add_echo(input, &output, in_gain, out_gain, delays, decays).unwrap_or_else(|e| e)
}

fn execute_noise_gate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let range = args.get("range").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let attack = args.get("attack").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let release = args.get("release").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::noise_gate(input, &output, threshold, range, attack, release)
        .unwrap_or_else(|e| e)
}

fn execute_noise_gate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let range = args.get("range").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let attack = args.get("attack").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let release = args.get("release").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::noise_gate(input, &output, threshold, range, attack, release)
        .unwrap_or_else(|e| e)
}

fn execute_compress_dynamics_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let ratio = args.get("ratio").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let attack = args.get("attack").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let release = args.get("release").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let makeup = args.get("makeup").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::compress_dynamics(input, &output, threshold, ratio, attack, release, makeup)
        .unwrap_or_else(|e| e)
}

fn execute_compress_dynamics_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let ratio = args.get("ratio").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let attack = args.get("attack").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let release = args.get("release").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let makeup = args.get("makeup").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::compress_dynamics(input, &output, threshold, ratio, attack, release, makeup)
        .unwrap_or_else(|e| e)
}

fn execute_add_chorus_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let in_gain = args.get("in_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let out_gain = args.get("out_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let delays = args.get("delays").and_then(|v| v.as_str()).unwrap_or("");
    let decays = args.get("decays").and_then(|v| v.as_str()).unwrap_or("");
    let speeds = args.get("speeds").and_then(|v| v.as_str()).unwrap_or("");
    let depths = args.get("depths").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::add_chorus(
        input, &output, in_gain, out_gain, delays, decays, speeds, depths,
    )
    .unwrap_or_else(|e| e)
}

fn execute_add_chorus_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let in_gain = args.get("in_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let out_gain = args.get("out_gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let delays = args.get("delays").and_then(|v| v.as_str()).unwrap_or("");
    let decays = args.get("decays").and_then(|v| v.as_str()).unwrap_or("");
    let speeds = args.get("speeds").and_then(|v| v.as_str()).unwrap_or("");
    let depths = args.get("depths").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::add_chorus(
        input, &output, in_gain, out_gain, delays, decays, speeds, depths,
    )
    .unwrap_or_else(|e| e)
}

fn execute_widen_stereo_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let delay = args.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let feedback = args.get("feedback").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let crossfeed = args
        .get("crossfeed")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let drymix = args.get("drymix").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::widen_stereo(input, &output, delay, feedback, crossfeed, drymix)
        .unwrap_or_else(|e| e)
}

fn execute_widen_stereo_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let delay = args.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let feedback = args.get("feedback").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let crossfeed = args
        .get("crossfeed")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let drymix = args.get("drymix").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::widen_stereo(input, &output, delay, feedback, crossfeed, drymix)
        .unwrap_or_else(|e| e)
}

fn execute_normalize_speech_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let peak = args.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::normalize_speech(input, &output, peak, strength).unwrap_or_else(|e| e)
}

fn execute_normalize_speech_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let peak = args.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::normalize_speech(input, &output, peak, strength).unwrap_or_else(|e| e)
}

fn execute_remove_silence_simple_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let periods = args.get("periods").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::audio::remove_silence_simple(input, &output, threshold, duration, periods)
        .unwrap_or_else(|e| e)
}

fn execute_remove_silence_simple_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let periods = args.get("periods").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::audio::remove_silence_simple(input, &output, threshold, duration, periods)
        .unwrap_or_else(|e| e)
}

fn execute_soft_clip_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let clip_type = args
        .get("clip_type")
        .and_then(|v| v.as_str())
        .unwrap_or("tanh");
    let param = args.get("param").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::soft_clip_audio(input, &output, clip_type, param).unwrap_or_else(|e| e)
}

fn execute_soft_clip_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let clip_type = args
        .get("clip_type")
        .and_then(|v| v.as_str())
        .unwrap_or("tanh");
    let param = args.get("param").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::soft_clip_audio(input, &output, clip_type, param).unwrap_or_else(|e| e)
}

fn execute_segment_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_pattern = args["output_pattern"].as_str().unwrap_or("");
    let output_pattern_out = ensure_outputs_directory(output_pattern);
    let segment_time = args
        .get("segment_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    let reset_str = args
        .get("reset_timestamps")
        .and_then(|v| v.as_str())
        .unwrap_or("true");
    let reset = reset_str != "false";
    crate::core::segment_video(input, &output_pattern_out, segment_time, reset)
        .unwrap_or_else(|e| e)
}

fn execute_segment_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_pattern = args
        .get("output_pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_pattern_out = ensure_outputs_directory(output_pattern);
    let segment_time = args
        .get("segment_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    let reset_str = args
        .get("reset_timestamps")
        .and_then(|v| v.as_str())
        .unwrap_or("true");
    let reset = reset_str != "false";
    crate::core::segment_video(input, &output_pattern_out, segment_time, reset)
        .unwrap_or_else(|e| e)
}

fn execute_pad_video_time_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let start_duration = args
        .get("start_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let stop_duration = args
        .get("stop_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::core::pad_video_time(input, &output, start_duration, stop_duration, color)
        .unwrap_or_else(|e| e)
}

fn execute_pad_video_time_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let start_duration = args
        .get("start_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let stop_duration = args
        .get("stop_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::core::pad_video_time(input, &output, start_duration, stop_duration, color)
        .unwrap_or_else(|e| e)
}

// ============================================================================
// PHASE I BATCH 2 — Executor Functions
// ============================================================================

fn execute_select_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let expr = args.get("expr").and_then(|v| v.as_str()).unwrap_or("");
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::select_frames(input, &output, expr, fps).unwrap_or_else(|e| e)
}

fn execute_select_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let expr = args.get("expr").and_then(|v| v.as_str()).unwrap_or("");
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::select_frames(input, &output, expr, fps).unwrap_or_else(|e| e)
}

fn execute_posterize_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let levels = args.get("levels").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    crate::visual::posterize_video(input, &output, levels).unwrap_or_else(|e| e)
}

fn execute_posterize_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let levels = args.get("levels").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    crate::visual::posterize_video(input, &output, levels).unwrap_or_else(|e| e)
}

fn execute_solarize_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_u64())
        .unwrap_or(128) as u32;
    crate::visual::solarize_video(input, &output, threshold).unwrap_or_else(|e| e)
}

fn execute_solarize_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_u64())
        .unwrap_or(128) as u32;
    crate::visual::solarize_video(input, &output, threshold).unwrap_or_else(|e| e)
}

fn execute_apply_dilation_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let t0 = args
        .get("threshold0")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t1 = args
        .get("threshold1")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t2 = args
        .get("threshold2")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t3 = args
        .get("threshold3")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let coords = args
        .get("coordinates")
        .and_then(|v| v.as_u64())
        .unwrap_or(255) as u32;
    crate::visual::apply_dilation(input, &output, t0, t1, t2, t3, coords).unwrap_or_else(|e| e)
}

fn execute_apply_dilation_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let t0 = args
        .get("threshold0")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t1 = args
        .get("threshold1")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t2 = args
        .get("threshold2")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t3 = args
        .get("threshold3")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let coords = args
        .get("coordinates")
        .and_then(|v| v.as_u64())
        .unwrap_or(255) as u32;
    crate::visual::apply_dilation(input, &output, t0, t1, t2, t3, coords).unwrap_or_else(|e| e)
}

fn execute_apply_erosion_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let t0 = args
        .get("threshold0")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t1 = args
        .get("threshold1")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t2 = args
        .get("threshold2")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t3 = args
        .get("threshold3")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let coords = args
        .get("coordinates")
        .and_then(|v| v.as_u64())
        .unwrap_or(255) as u32;
    crate::visual::apply_erosion(input, &output, t0, t1, t2, t3, coords).unwrap_or_else(|e| e)
}

fn execute_apply_erosion_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let t0 = args
        .get("threshold0")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t1 = args
        .get("threshold1")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t2 = args
        .get("threshold2")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let t3 = args
        .get("threshold3")
        .and_then(|v| v.as_u64())
        .unwrap_or(65535) as u32;
    let coords = args
        .get("coordinates")
        .and_then(|v| v.as_u64())
        .unwrap_or(255) as u32;
    crate::visual::apply_erosion(input, &output, t0, t1, t2, t3, coords).unwrap_or_else(|e| e)
}

fn execute_apply_median_filter_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_median_filter(input, &output, radius, planes).unwrap_or_else(|e| e)
}

fn execute_apply_median_filter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_median_filter(input, &output, radius, planes).unwrap_or_else(|e| e)
}

fn execute_apply_histogram_eq_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.2);
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.21);
    let antibanding = args
        .get("antibanding")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    crate::visual::apply_histogram_eq(input, &output, strength, intensity, antibanding)
        .unwrap_or_else(|e| e)
}

fn execute_apply_histogram_eq_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.2);
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.21);
    let antibanding = args
        .get("antibanding")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    crate::visual::apply_histogram_eq(input, &output, strength, intensity, antibanding)
        .unwrap_or_else(|e| e)
}

fn execute_apply_clahe_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let clip_limit = args
        .get("clip_limit")
        .and_then(|v| v.as_f64())
        .unwrap_or(25.0);
    let nb_tiles_x = args.get("nb_tiles_x").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    let nb_tiles_y = args.get("nb_tiles_y").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    crate::visual::apply_clahe(input, &output, clip_limit, nb_tiles_x, nb_tiles_y)
        .unwrap_or_else(|e| e)
}

fn execute_apply_clahe_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let clip_limit = args
        .get("clip_limit")
        .and_then(|v| v.as_f64())
        .unwrap_or(25.0);
    let nb_tiles_x = args.get("nb_tiles_x").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    let nb_tiles_y = args.get("nb_tiles_y").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    crate::visual::apply_clahe(input, &output, clip_limit, nb_tiles_x, nb_tiles_y)
        .unwrap_or_else(|e| e)
}

fn execute_apply_deblock_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let filter_type = args
        .get("filter_type")
        .and_then(|v| v.as_u64())
        .unwrap_or(4) as u32;
    let block_size = args.get("block_size").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_deblock(input, &output, filter_type, block_size, strength, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_deblock_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let filter_type = args
        .get("filter_type")
        .and_then(|v| v.as_u64())
        .unwrap_or(4) as u32;
    let block_size = args.get("block_size").and_then(|v| v.as_u64()).unwrap_or(8) as u32;
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_deblock(input, &output, filter_type, block_size, strength, planes)
        .unwrap_or_else(|e| e)
}

fn execute_adjust_hue_saturation_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let lightness = args
        .get("lightness")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::adjust_hue_saturation(input, &output, hue, saturation, intensity, lightness)
        .unwrap_or_else(|e| e)
}

fn execute_adjust_hue_saturation_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let intensity = args
        .get("intensity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let lightness = args
        .get("lightness")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::adjust_hue_saturation(input, &output, hue, saturation, intensity, lightness)
        .unwrap_or_else(|e| e)
}

fn execute_apply_convolution_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let matrix = args.get("matrix").and_then(|v| v.as_str()).unwrap_or("");
    let rdiv = args.get("rdiv").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bias = args.get("bias").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_convolution(input, &output, matrix, rdiv, bias, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_convolution_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let matrix = args.get("matrix").and_then(|v| v.as_str()).unwrap_or("");
    let rdiv = args.get("rdiv").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bias = args.get("bias").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_convolution(input, &output, matrix, rdiv, bias, planes)
        .unwrap_or_else(|e| e)
}

fn execute_reverse_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::audio::reverse_audio(input, &output).unwrap_or_else(|e| e)
}

fn execute_reverse_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::audio::reverse_audio(input, &output).unwrap_or_else(|e| e)
}

fn execute_blend_audio_streams_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args["secondary_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let duration = args
        .get("duration")
        .and_then(|v| v.as_str())
        .unwrap_or("longest");
    let dropout = args
        .get("dropout_transition")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    crate::audio::blend_audio_streams(input, secondary, &output, duration, dropout)
        .unwrap_or_else(|e| e)
}

fn execute_blend_audio_streams_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let duration = args
        .get("duration")
        .and_then(|v| v.as_str())
        .unwrap_or("longest");
    let dropout = args
        .get("dropout_transition")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    crate::audio::blend_audio_streams(input, secondary, &output, duration, dropout)
        .unwrap_or_else(|e| e)
}

fn execute_measure_silence_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let noise_db = args
        .get("noise_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-30.0);
    let duration_s = args
        .get("duration_s")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    crate::audio::measure_silence(input, noise_db, duration_s).unwrap_or_else(|e| e)
}

fn execute_measure_silence_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let noise_db = args
        .get("noise_db")
        .and_then(|v| v.as_f64())
        .unwrap_or(-30.0);
    let duration_s = args
        .get("duration_s")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    crate::audio::measure_silence(input, noise_db, duration_s).unwrap_or_else(|e| e)
}

fn execute_measure_audio_spectrum_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1024) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(512) as u32;
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("combined");
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("intensity");
    crate::audio::measure_audio_spectrum(input, &output, width, height, mode, color)
        .unwrap_or_else(|e| e)
}

fn execute_measure_audio_spectrum_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1024) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(512) as u32;
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("combined");
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("intensity");
    crate::audio::measure_audio_spectrum(input, &output, width, height, mode, color)
        .unwrap_or_else(|e| e)
}

// ============================================================================
// PHASE I BATCH 4 — Executor Functions
// ============================================================================

fn execute_apply_negate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let components = args.get("components").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_negate(input, &output, components).unwrap_or_else(|e| e)
}
fn execute_apply_negate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let components = args.get("components").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_negate(input, &output, components).unwrap_or_else(|e| e)
}

fn execute_apply_pixelize_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::apply_pixelize(input, &output, width, height, mode).unwrap_or_else(|e| e)
}
fn execute_apply_pixelize_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::apply_pixelize(input, &output, width, height, mode).unwrap_or_else(|e| e)
}

fn execute_apply_colorlevels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rimin = args.get("rimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rimax = args.get("rimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gimin = args.get("gimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gimax = args.get("gimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bimin = args.get("bimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bimax = args.get("bimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let romin = args.get("romin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let romax = args.get("romax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_colorlevels(
        input, &output, rimin, rimax, gimin, gimax, bimin, bimax, romin, romax,
    )
    .unwrap_or_else(|e| e)
}
fn execute_apply_colorlevels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rimin = args.get("rimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rimax = args.get("rimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gimin = args.get("gimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gimax = args.get("gimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let bimin = args.get("bimin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bimax = args.get("bimax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let romin = args.get("romin").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let romax = args.get("romax").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_colorlevels(
        input, &output, rimin, rimax, gimin, gimax, bimin, bimax, romin, romax,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_pseudocolor_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let preset = args.get("preset").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_pseudocolor(input, &output, preset, opacity).unwrap_or_else(|e| e)
}
fn execute_apply_pseudocolor_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let preset = args.get("preset").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_pseudocolor(input, &output, preset, opacity).unwrap_or_else(|e| e)
}

fn execute_apply_colorhold_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let color = args.get("color").and_then(|v| v.as_str()).unwrap_or("red");
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_colorhold(input, &output, color, similarity, blend).unwrap_or_else(|e| e)
}
fn execute_apply_colorhold_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let color = args.get("color").and_then(|v| v.as_str()).unwrap_or("red");
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_colorhold(input, &output, color, similarity, blend).unwrap_or_else(|e| e)
}

fn execute_apply_shuffleplanes_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let map0 = args.get("map0").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let map1 = args.get("map1").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let map2 = args.get("map2").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let map3 = args.get("map3").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    crate::visual::apply_shuffleplanes(input, &output, map0, map1, map2, map3).unwrap_or_else(|e| e)
}
fn execute_apply_shuffleplanes_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let map0 = args.get("map0").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let map1 = args.get("map1").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let map2 = args.get("map2").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let map3 = args.get("map3").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    crate::visual::apply_shuffleplanes(input, &output, map0, map1, map2, map3).unwrap_or_else(|e| e)
}

fn execute_detect_black_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let d = args
        .get("black_min_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    let pbr = args
        .get("picture_black_ratio_th")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.98);
    let pbt = args
        .get("pixel_black_th")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.10);
    crate::visual::detect_black_frames(input, d, pbr, pbt).unwrap_or_else(|e| e)
}
fn execute_detect_black_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let d = args
        .get("black_min_duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    let pbr = args
        .get("picture_black_ratio_th")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.98);
    let pbt = args
        .get("pixel_black_th")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.10);
    crate::visual::detect_black_frames(input, d, pbr, pbt).unwrap_or_else(|e| e)
}

fn execute_detect_interlace_type_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::visual::detect_interlace_type(input).unwrap_or_else(|e| e)
}
fn execute_detect_interlace_type_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::detect_interlace_type(input).unwrap_or_else(|e| e)
}

fn execute_apply_vstack_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args["secondary_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shortest = args
        .get("shortest")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::visual::apply_vstack(input, secondary, &output, shortest).unwrap_or_else(|e| e)
}
fn execute_apply_vstack_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shortest = args
        .get("shortest")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::visual::apply_vstack(input, secondary, &output, shortest).unwrap_or_else(|e| e)
}

fn execute_apply_hstack_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args["secondary_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shortest = args
        .get("shortest")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::visual::apply_hstack(input, secondary, &output, shortest).unwrap_or_else(|e| e)
}
fn execute_apply_hstack_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shortest = args
        .get("shortest")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::visual::apply_hstack(input, secondary, &output, shortest).unwrap_or_else(|e| e)
}

fn execute_apply_setdar_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let dar = args.get("dar").and_then(|v| v.as_str()).unwrap_or("16/9");
    crate::visual::apply_setdar(input, &output, dar).unwrap_or_else(|e| e)
}
fn execute_apply_setdar_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let dar = args.get("dar").and_then(|v| v.as_str()).unwrap_or("16/9");
    crate::visual::apply_setdar(input, &output, dar).unwrap_or_else(|e| e)
}

fn execute_apply_stereo3d_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let inf = args
        .get("input_format")
        .and_then(|v| v.as_str())
        .unwrap_or("sbsl");
    let outf = args
        .get("output_format")
        .and_then(|v| v.as_str())
        .unwrap_or("arcd");
    crate::visual::apply_stereo3d(input, &output, inf, outf).unwrap_or_else(|e| e)
}
fn execute_apply_stereo3d_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let inf = args
        .get("input_format")
        .and_then(|v| v.as_str())
        .unwrap_or("sbsl");
    let outf = args
        .get("output_format")
        .and_then(|v| v.as_str())
        .unwrap_or("arcd");
    crate::visual::apply_stereo3d(input, &output, inf, outf).unwrap_or_else(|e| e)
}

fn execute_apply_telecine_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("23");
    let first_field = args
        .get("first_field")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    crate::visual::apply_telecine(input, &output, pattern, first_field).unwrap_or_else(|e| e)
}
fn execute_apply_telecine_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("23");
    let first_field = args
        .get("first_field")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    crate::visual::apply_telecine(input, &output, pattern, first_field).unwrap_or_else(|e| e)
}

fn execute_apply_pullup_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::visual::apply_pullup(input, &output).unwrap_or_else(|e| e)
}
fn execute_apply_pullup_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::visual::apply_pullup(input, &output).unwrap_or_else(|e| e)
}

fn execute_select_thumbnail_frame_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let n = args.get("n").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    crate::visual::select_thumbnail_frame(input, &output, n).unwrap_or_else(|e| e)
}
fn execute_select_thumbnail_frame_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let n = args.get("n").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    crate::visual::select_thumbnail_frame(input, &output, n).unwrap_or_else(|e| e)
}

// ============================================================================
// PHASE I BATCH 3 — Executor Functions
// ============================================================================

fn execute_apply_gaussian_blur_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(3.0);
    let steps = args.get("steps").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_gaussian_blur(input, &output, sigma, steps, planes).unwrap_or_else(|e| e)
}

fn execute_apply_gaussian_blur_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(3.0);
    let steps = args.get("steps").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_gaussian_blur(input, &output, sigma, steps, planes).unwrap_or_else(|e| e)
}

fn execute_apply_box_blur_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size_x = args.get("size_x").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let size_y = args.get("size_y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_box_blur(input, &output, size_x, size_y, planes).unwrap_or_else(|e| e)
}

fn execute_apply_box_blur_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size_x = args.get("size_x").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let size_y = args.get("size_y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_box_blur(input, &output, size_x, size_y, planes).unwrap_or_else(|e| e)
}

fn execute_apply_smart_blur_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma_radius = args
        .get("luma_radius")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let luma_strength = args
        .get("luma_strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(-0.3);
    let luma_threshold = args
        .get("luma_threshold")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    crate::visual::apply_smart_blur(input, &output, luma_radius, luma_strength, luma_threshold)
        .unwrap_or_else(|e| e)
}

fn execute_apply_smart_blur_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let luma_radius = args
        .get("luma_radius")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let luma_strength = args
        .get("luma_strength")
        .and_then(|v| v.as_f64())
        .unwrap_or(-0.3);
    let luma_threshold = args
        .get("luma_threshold")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    crate::visual::apply_smart_blur(input, &output, luma_radius, luma_strength, luma_threshold)
        .unwrap_or_else(|e| e)
}

fn execute_add_film_grain_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let all_strength = args
        .get("all_strength")
        .and_then(|v| v.as_u64())
        .unwrap_or(8) as u32;
    let flags = args.get("flags").and_then(|v| v.as_str()).unwrap_or("a");
    crate::visual::add_film_grain(input, &output, all_strength, flags).unwrap_or_else(|e| e)
}

fn execute_add_film_grain_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let all_strength = args
        .get("all_strength")
        .and_then(|v| v.as_u64())
        .unwrap_or(8) as u32;
    let flags = args.get("flags").and_then(|v| v.as_str()).unwrap_or("a");
    crate::visual::add_film_grain(input, &output, all_strength, flags).unwrap_or_else(|e| e)
}

fn execute_apply_rotate_angle_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let angle_rad = args
        .get("angle_rad")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let fillcolor = args
        .get("fillcolor")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    let expand = args
        .get("expand")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::transform::apply_rotate_angle(input, &output, angle_rad, fillcolor, expand)
        .unwrap_or_else(|e| e)
}

fn execute_apply_rotate_angle_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let angle_rad = args
        .get("angle_rad")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let fillcolor = args
        .get("fillcolor")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    let expand = args
        .get("expand")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::transform::apply_rotate_angle(input, &output, angle_rad, fillcolor, expand)
        .unwrap_or_else(|e| e)
}

fn execute_apply_geq_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lum_expr = args.get("lum_expr").and_then(|v| v.as_str()).unwrap_or("");
    let cb_expr = args.get("cb_expr").and_then(|v| v.as_str()).unwrap_or("");
    let cr_expr = args.get("cr_expr").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::apply_geq(input, &output, lum_expr, cb_expr, cr_expr).unwrap_or_else(|e| e)
}

fn execute_apply_geq_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lum_expr = args.get("lum_expr").and_then(|v| v.as_str()).unwrap_or("");
    let cb_expr = args.get("cb_expr").and_then(|v| v.as_str()).unwrap_or("");
    let cr_expr = args.get("cr_expr").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::apply_geq(input, &output, lum_expr, cb_expr, cr_expr).unwrap_or_else(|e| e)
}

fn execute_apply_colorchannelmixer_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rr = args.get("rr").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let rg = args.get("rg").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rb = args.get("rb").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gr = args.get("gr").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gg = args.get("gg").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gb = args.get("gb").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let br = args.get("br").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bg = args.get("bg").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bb = args.get("bb").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_colorchannelmixer(input, &output, rr, rg, rb, gr, gg, gb, br, bg, bb)
        .unwrap_or_else(|e| e)
}

fn execute_apply_colorchannelmixer_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let rr = args.get("rr").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let rg = args.get("rg").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rb = args.get("rb").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gr = args.get("gr").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let gg = args.get("gg").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gb = args.get("gb").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let br = args.get("br").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bg = args.get("bg").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let bb = args.get("bb").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_colorchannelmixer(input, &output, rr, rg, rb, gr, gg, gb, br, bg, bb)
        .unwrap_or_else(|e| e)
}

fn execute_apply_atadenoise_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let window_size = args
        .get("window_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(9) as u32;
    let threshold_a = args
        .get("threshold_a")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.02);
    let threshold_b = args
        .get("threshold_b")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.04);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_atadenoise(
        input,
        &output,
        window_size,
        threshold_a,
        threshold_b,
        planes,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_atadenoise_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let window_size = args
        .get("window_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(9) as u32;
    let threshold_a = args
        .get("threshold_a")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.02);
    let threshold_b = args
        .get("threshold_b")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.04);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_atadenoise(
        input,
        &output,
        window_size,
        threshold_a,
        threshold_b,
        planes,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_vaguedenoiser_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    let method = args.get("method").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let nsteps = args.get("nsteps").and_then(|v| v.as_u64()).unwrap_or(6) as u32;
    let percent = args.get("percent").and_then(|v| v.as_f64()).unwrap_or(85.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_vaguedenoiser(input, &output, threshold, method, nsteps, percent, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_vaguedenoiser_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    let method = args.get("method").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let nsteps = args.get("nsteps").and_then(|v| v.as_u64()).unwrap_or(6) as u32;
    let percent = args.get("percent").and_then(|v| v.as_f64()).unwrap_or(85.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_vaguedenoiser(input, &output, threshold, method, nsteps, percent, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_fftdnoiz_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let amount = args.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.96);
    let block_size = args
        .get("block_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(32) as u32;
    let overlap = args.get("overlap").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_fftdnoiz(input, &output, sigma, amount, block_size, overlap, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_fftdnoiz_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let amount = args.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.96);
    let block_size = args
        .get("block_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(32) as u32;
    let overlap = args.get("overlap").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_fftdnoiz(input, &output, sigma, amount, block_size, overlap, planes)
        .unwrap_or_else(|e| e)
}

fn execute_generate_waveform_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(240) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("line");
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white");
    crate::audio::generate_waveform_video(input, &output, width, height, mode, color)
        .unwrap_or_else(|e| e)
}

fn execute_generate_waveform_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(240) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("line");
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("white");
    crate::audio::generate_waveform_video(input, &output, width, height, mode, color)
        .unwrap_or_else(|e| e)
}

fn execute_apply_lut3d_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lut_file = args.get("lut_file").and_then(|v| v.as_str()).unwrap_or("");
    let interp = args
        .get("interp")
        .and_then(|v| v.as_str())
        .unwrap_or("tetrahedral");
    crate::visual::apply_lut3d(input, &output, lut_file, interp).unwrap_or_else(|e| e)
}

fn execute_apply_lut3d_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lut_file = args.get("lut_file").and_then(|v| v.as_str()).unwrap_or("");
    let interp = args
        .get("interp")
        .and_then(|v| v.as_str())
        .unwrap_or("tetrahedral");
    crate::visual::apply_lut3d(input, &output, lut_file, interp).unwrap_or_else(|e| e)
}

fn execute_measure_siti_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::visual::measure_siti(input).unwrap_or_else(|e| e)
}

fn execute_measure_siti_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::measure_siti(input).unwrap_or_else(|e| e)
}

fn execute_create_test_pattern_claude(args: &Value) -> String {
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("smptebars");
    let framerate = args
        .get("framerate")
        .and_then(|v| v.as_f64())
        .unwrap_or(25.0);
    crate::core::create_test_pattern(&output, width, height, duration, pattern, framerate)
        .unwrap_or_else(|e| e)
}

fn execute_create_test_pattern_gemini(args: &HashMap<String, Value>) -> String {
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("smptebars");
    let framerate = args
        .get("framerate")
        .and_then(|v| v.as_f64())
        .unwrap_or(25.0);
    crate::core::create_test_pattern(&output, width, height, duration, pattern, framerate)
        .unwrap_or_else(|e| e)
}

fn execute_apply_amplify_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let factor = args.get("factor").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_amplify(input, &output, radius, factor, threshold, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_amplify_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    let factor = args.get("factor").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_amplify(input, &output, radius, factor, threshold, planes)
        .unwrap_or_else(|e| e)
}

// ============================================================
// PHASE I BATCH 5 EXECUTORS
// ============================================================

fn execute_apply_threshold_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_threshold(input, &output, planes).unwrap_or_else(|e| e)
}

fn execute_apply_threshold_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_threshold(input, &output, planes).unwrap_or_else(|e| e)
}

fn execute_apply_maskedclamp_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let undershoot = args.get("undershoot").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let overshoot = args.get("overshoot").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_maskedclamp(input, &output, undershoot, overshoot, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_maskedclamp_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let undershoot = args.get("undershoot").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let overshoot = args.get("overshoot").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_maskedclamp(input, &output, undershoot, overshoot, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_roberts_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_roberts(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_roberts_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_roberts(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_sobel_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_sobel(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_sobel_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_sobel(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_prewitt_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_prewitt(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_prewitt_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_prewitt(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_kirsch_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_kirsch(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_kirsch_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let delta = args.get("delta").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_kirsch(input, &output, planes, scale, delta).unwrap_or_else(|e| e)
}

fn execute_apply_video_limiter_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let min = args.get("min").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let max = args.get("max").and_then(|v| v.as_u64()).unwrap_or(65535) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_video_limiter(input, &output, min, max, planes).unwrap_or_else(|e| e)
}

fn execute_apply_video_limiter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let min = args.get("min").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let max = args.get("max").and_then(|v| v.as_u64()).unwrap_or(65535) as u32;
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_video_limiter(input, &output, min, max, planes).unwrap_or_else(|e| e)
}

fn execute_apply_bilateral_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma_s = args.get("sigmaS").and_then(|v| v.as_f64()).unwrap_or(0.1);
    let sigma_r = args.get("sigmaR").and_then(|v| v.as_f64()).unwrap_or(0.1);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_bilateral(input, &output, sigma_s, sigma_r, planes).unwrap_or_else(|e| e)
}

fn execute_apply_bilateral_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sigma_s = args.get("sigmaS").and_then(|v| v.as_f64()).unwrap_or(0.1);
    let sigma_r = args.get("sigmaR").and_then(|v| v.as_f64()).unwrap_or(0.1);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_bilateral(input, &output, sigma_s, sigma_r, planes).unwrap_or_else(|e| e)
}

fn execute_apply_unsharp_mask_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lx = args.get("luma_x").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let ly = args.get("luma_y").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let la = args
        .get("luma_amount")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let cx = args.get("chroma_x").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let cy = args.get("chroma_y").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let ca = args
        .get("chroma_amount")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::apply_unsharp_mask(input, &output, lx, ly, la, cx, cy, ca).unwrap_or_else(|e| e)
}

fn execute_apply_unsharp_mask_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let lx = args.get("luma_x").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let ly = args.get("luma_y").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let la = args
        .get("luma_amount")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let cx = args.get("chroma_x").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let cy = args.get("chroma_y").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let ca = args
        .get("chroma_amount")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::visual::apply_unsharp_mask(input, &output, lx, ly, la, cx, cy, ca).unwrap_or_else(|e| e)
}

fn execute_apply_lagfun_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let decay = args.get("decay").and_then(|v| v.as_f64()).unwrap_or(0.95);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_lagfun(input, &output, decay, planes).unwrap_or_else(|e| e)
}

fn execute_apply_lagfun_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let decay = args.get("decay").and_then(|v| v.as_f64()).unwrap_or(0.95);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_lagfun(input, &output, decay, planes).unwrap_or_else(|e| e)
}

fn execute_apply_tinterlace_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let flags = args.get("flags").and_then(|v| v.as_str()).unwrap_or("vlpf");
    crate::visual::apply_tinterlace(input, &output, mode, flags).unwrap_or_else(|e| e)
}

fn execute_apply_tinterlace_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let flags = args.get("flags").and_then(|v| v.as_str()).unwrap_or("vlpf");
    crate::visual::apply_tinterlace(input, &output, mode, flags).unwrap_or_else(|e| e)
}

fn execute_apply_datascope_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size = args.get("size").and_then(|v| v.as_str()).unwrap_or("hd720");
    let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(0.75);
    let axis = args.get("axis").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::visual::apply_datascope(input, &output, size, x, y, mode, opacity, axis)
        .unwrap_or_else(|e| e)
}

fn execute_apply_datascope_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size = args.get("size").and_then(|v| v.as_str()).unwrap_or("hd720");
    let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let opacity = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(0.75);
    let axis = args.get("axis").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::visual::apply_datascope(input, &output, size, x, y, mode, opacity, axis)
        .unwrap_or_else(|e| e)
}

fn execute_apply_fspp_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let use_bframe_qp = args
        .get("use_bframe_qp")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::visual::apply_fspp(input, &output, quality, strength, use_bframe_qp)
        .unwrap_or_else(|e| e)
}

fn execute_apply_fspp_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let use_bframe_qp = args
        .get("use_bframe_qp")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::visual::apply_fspp(input, &output, quality, strength, use_bframe_qp)
        .unwrap_or_else(|e| e)
}

fn execute_apply_haas_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let side_gain = args
        .get("side_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let middle_source = args
        .get("middle_source")
        .and_then(|v| v.as_str())
        .unwrap_or("mid");
    let middle_phase = args
        .get("middle_phase")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let left_delay = args
        .get("left_delay")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.5);
    let left_balance = args
        .get("left_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    let right_delay = args
        .get("right_delay")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.5);
    let right_balance = args
        .get("right_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::apply_haas(
        input,
        &output,
        level_in,
        level_out,
        side_gain,
        middle_source,
        middle_phase,
        left_delay,
        left_balance,
        right_delay,
        right_balance,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_haas_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let side_gain = args
        .get("side_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let middle_source = args
        .get("middle_source")
        .and_then(|v| v.as_str())
        .unwrap_or("mid");
    let middle_phase = args
        .get("middle_phase")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let left_delay = args
        .get("left_delay")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.5);
    let left_balance = args
        .get("left_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    let right_delay = args
        .get("right_delay")
        .and_then(|v| v.as_f64())
        .unwrap_or(2.5);
    let right_balance = args
        .get("right_balance")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::apply_haas(
        input,
        &output,
        level_in,
        level_out,
        side_gain,
        middle_source,
        middle_phase,
        left_delay,
        left_balance,
        right_delay,
        right_balance,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_aemphasis_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("reproduction");
    let emph_type = args
        .get("emph_type")
        .and_then(|v| v.as_str())
        .unwrap_or("cd");
    crate::audio::apply_aemphasis(input, &output, level_in, level_out, mode, emph_type)
        .unwrap_or_else(|e| e)
}

fn execute_apply_aemphasis_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("reproduction");
    let emph_type = args
        .get("emph_type")
        .and_then(|v| v.as_str())
        .unwrap_or("cd");
    crate::audio::apply_aemphasis(input, &output, level_in, level_out, mode, emph_type)
        .unwrap_or_else(|e| e)
}

// ============================================================
// PHASE I BATCH 6 EXECUTORS
// ============================================================

fn execute_apply_colormatrix_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let src = args.get("src").and_then(|v| v.as_str()).unwrap_or("bt601");
    let dst = args.get("dst").and_then(|v| v.as_str()).unwrap_or("bt709");
    crate::visual::apply_colormatrix(input, &output, src, dst).unwrap_or_else(|e| e)
}

fn execute_apply_colormatrix_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let src = args.get("src").and_then(|v| v.as_str()).unwrap_or("bt601");
    let dst = args.get("dst").and_then(|v| v.as_str()).unwrap_or("bt709");
    crate::visual::apply_colormatrix(input, &output, src, dst).unwrap_or_else(|e| e)
}

fn execute_apply_chromashift_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cbh = args.get("cbh").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let cbv = args.get("cbv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let crh = args.get("crh").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let crv = args.get("crv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::visual::apply_chromashift(input, &output, cbh, cbv, crh, crv).unwrap_or_else(|e| e)
}

fn execute_apply_chromashift_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cbh = args.get("cbh").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let cbv = args.get("cbv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let crh = args.get("crh").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let crv = args.get("crv").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    crate::visual::apply_chromashift(input, &output, cbh, cbv, crh, crv).unwrap_or_else(|e| e)
}

fn execute_apply_cas_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_cas(input, &output, strength, planes).unwrap_or_else(|e| e)
}

fn execute_apply_cas_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    crate::visual::apply_cas(input, &output, strength, planes).unwrap_or_else(|e| e)
}

fn execute_apply_nlmeans_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let s = args.get("s").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let p = args.get("p").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let pc = args.get("pc").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let r = args.get("r").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    let rc = args.get("rc").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::apply_nlmeans_video(input, &output, s, p, pc, r, rc).unwrap_or_else(|e| e)
}

fn execute_apply_nlmeans_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let s = args.get("s").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let p = args.get("p").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let pc = args.get("pc").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let r = args.get("r").and_then(|v| v.as_u64()).unwrap_or(7) as u32;
    let rc = args.get("rc").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::apply_nlmeans_video(input, &output, s, p, pc, r, rc).unwrap_or_else(|e| e)
}

fn execute_apply_spp_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let qp = args.get("qp").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("hard");
    crate::visual::apply_spp(input, &output, quality, qp, mode).unwrap_or_else(|e| e)
}

fn execute_apply_spp_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let qp = args.get("qp").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("hard");
    crate::visual::apply_spp(input, &output, quality, qp, mode).unwrap_or_else(|e| e)
}

fn execute_apply_pp_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let subfilters = args
        .get("subfilters")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    crate::visual::apply_pp(input, &output, subfilters).unwrap_or_else(|e| e)
}

fn execute_apply_pp_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let subfilters = args
        .get("subfilters")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    crate::visual::apply_pp(input, &output, subfilters).unwrap_or_else(|e| e)
}

fn execute_apply_mestimate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let method = args.get("method").and_then(|v| v.as_str()).unwrap_or("esa");
    let mb_size = args.get("mb_size").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    let search_param = args
        .get("search_param")
        .and_then(|v| v.as_u64())
        .unwrap_or(7) as u32;
    crate::visual::apply_mestimate(input, &output, method, mb_size, search_param)
        .unwrap_or_else(|e| e)
}

fn execute_apply_mestimate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let method = args.get("method").and_then(|v| v.as_str()).unwrap_or("esa");
    let mb_size = args.get("mb_size").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    let search_param = args
        .get("search_param")
        .and_then(|v| v.as_u64())
        .unwrap_or(7) as u32;
    crate::visual::apply_mestimate(input, &output, method, mb_size, search_param)
        .unwrap_or_else(|e| e)
}

fn execute_apply_midequalizer_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_midequalizer(input, secondary, &output, planes).unwrap_or_else(|e| e)
}

fn execute_apply_midequalizer_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_midequalizer(input, secondary, &output, planes).unwrap_or_else(|e| e)
}

fn execute_apply_median_spatial_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let radius_v = args.get("radiusV").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let percentile = args
        .get("percentile")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_median_spatial(input, &output, radius, radius_v, percentile, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_median_spatial_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let radius_v = args.get("radiusV").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let percentile = args
        .get("percentile")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_median_spatial(input, &output, radius, radius_v, percentile, planes)
        .unwrap_or_else(|e| e)
}

fn execute_apply_acrusher_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let bits = args.get("bits").and_then(|v| v.as_f64()).unwrap_or(8.0);
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("log");
    let dc = args.get("dc").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let aa = args.get("aa").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let samples = args.get("samples").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let lfo = args.get("lfo").and_then(|v| v.as_bool()).unwrap_or(false);
    let lforange = args
        .get("lforange")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let lforate = args.get("lforate").and_then(|v| v.as_f64()).unwrap_or(0.3);
    crate::audio::apply_acrusher(
        input, &output, level_in, level_out, bits, mix, mode, dc, aa, samples, lfo, lforange,
        lforate,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_acrusher_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let bits = args.get("bits").and_then(|v| v.as_f64()).unwrap_or(8.0);
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("log");
    let dc = args.get("dc").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let aa = args.get("aa").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let samples = args.get("samples").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let lfo = args.get("lfo").and_then(|v| v.as_bool()).unwrap_or(false);
    let lforange = args
        .get("lforange")
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let lforate = args.get("lforate").and_then(|v| v.as_f64()).unwrap_or(0.3);
    crate::audio::apply_acrusher(
        input, &output, level_in, level_out, bits, mix, mode, dc, aa, samples, lfo, lforange,
        lforate,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_atempo_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let tempo = args.get("tempo").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_atempo(input, &output, tempo).unwrap_or_else(|e| e)
}

fn execute_apply_atempo_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let tempo = args.get("tempo").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_atempo(input, &output, tempo).unwrap_or_else(|e| e)
}

fn execute_apply_asetnsamples_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let nb_samples = args
        .get("nb_samples")
        .and_then(|v| v.as_u64())
        .unwrap_or(1024) as u32;
    let pad = args.get("pad").and_then(|v| v.as_bool()).unwrap_or(true);
    crate::audio::apply_asetnsamples(input, &output, nb_samples, pad).unwrap_or_else(|e| e)
}

fn execute_apply_asetnsamples_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let nb_samples = args
        .get("nb_samples")
        .and_then(|v| v.as_u64())
        .unwrap_or(1024) as u32;
    let pad = args.get("pad").and_then(|v| v.as_bool()).unwrap_or(true);
    crate::audio::apply_asetnsamples(input, &output, nb_samples, pad).unwrap_or_else(|e| e)
}

fn execute_apply_apad_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let packet_size = args
        .get("packet_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(4096) as u32;
    let pad_len = args.get("pad_len").and_then(|v| v.as_i64()).unwrap_or(0);
    let whole_len = args.get("whole_len").and_then(|v| v.as_i64()).unwrap_or(0);
    let pad_dur = args.get("pad_dur").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let whole_dur = args
        .get("whole_dur")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::audio::apply_apad(
        input,
        &output,
        packet_size,
        pad_len,
        whole_len,
        pad_dur,
        whole_dur,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_apad_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let packet_size = args
        .get("packet_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(4096) as u32;
    let pad_len = args.get("pad_len").and_then(|v| v.as_i64()).unwrap_or(0);
    let whole_len = args.get("whole_len").and_then(|v| v.as_i64()).unwrap_or(0);
    let pad_dur = args.get("pad_dur").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let whole_dur = args
        .get("whole_dur")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::audio::apply_apad(
        input,
        &output,
        packet_size,
        pad_len,
        whole_len,
        pad_dur,
        whole_dur,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_asubcut_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cutoff = args.get("cutoff").and_then(|v| v.as_f64()).unwrap_or(20.0);
    let order = args.get("order").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let level = args.get("level").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_asubcut(input, &output, cutoff, order, level).unwrap_or_else(|e| e)
}

fn execute_apply_asubcut_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cutoff = args.get("cutoff").and_then(|v| v.as_f64()).unwrap_or(20.0);
    let order = args.get("order").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let level = args.get("level").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_asubcut(input, &output, cutoff, order, level).unwrap_or_else(|e| e)
}

fn execute_apply_asupercut_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cutoff = args
        .get("cutoff")
        .and_then(|v| v.as_f64())
        .unwrap_or(20000.0);
    let order = args.get("order").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let level = args.get("level").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_asupercut(input, &output, cutoff, order, level).unwrap_or_else(|e| e)
}

fn execute_apply_asupercut_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cutoff = args
        .get("cutoff")
        .and_then(|v| v.as_f64())
        .unwrap_or(20000.0);
    let order = args.get("order").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let level = args.get("level").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_asupercut(input, &output, cutoff, order, level).unwrap_or_else(|e| e)
}

// PHASE I BATCH 7 EXECUTORS

fn execute_apply_xfade_transition_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args["secondary_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let transition = args
        .get("transition")
        .and_then(|v| v.as_str())
        .unwrap_or("fade");
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let offset = args.get("offset").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_xfade_transition(input, secondary, &output, transition, duration, offset)
        .unwrap_or_else(|e| e)
}

fn execute_apply_xfade_transition_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let transition = args
        .get("transition")
        .and_then(|v| v.as_str())
        .unwrap_or("fade");
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let offset = args.get("offset").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_xfade_transition(input, secondary, &output, transition, duration, offset)
        .unwrap_or_else(|e| e)
}

fn execute_apply_color_key_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("0x00FF00");
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_color_key(input, &output, color, similarity, blend).unwrap_or_else(|e| e)
}

fn execute_apply_color_key_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("0x00FF00");
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_color_key(input, &output, color, similarity, blend).unwrap_or_else(|e| e)
}

fn execute_apply_monochrome_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cb = args.get("cb").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cr = args.get("cr").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let size = args.get("size").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_monochrome(input, &output, cb, cr, size).unwrap_or_else(|e| e)
}

fn execute_apply_monochrome_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let cb = args.get("cb").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cr = args.get("cr").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let size = args.get("size").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_monochrome(input, &output, cb, cr, size).unwrap_or_else(|e| e)
}

fn execute_apply_maskedmerge_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let overlay = args["overlay_file"].as_str().unwrap_or("");
    let mask = args["mask_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_maskedmerge(input, overlay, mask, &output, planes).unwrap_or_else(|e| e)
}

fn execute_apply_maskedmerge_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let overlay = args
        .get("overlay_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mask = args.get("mask_file").and_then(|v| v.as_str()).unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let planes = args.get("planes").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    crate::visual::apply_maskedmerge(input, overlay, mask, &output, planes).unwrap_or_else(|e| e)
}

fn execute_convert_360_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let input_fmt = args
        .get("input_fmt")
        .and_then(|v| v.as_str())
        .unwrap_or("equirect");
    let output_fmt = args
        .get("output_fmt")
        .and_then(|v| v.as_str())
        .unwrap_or("flat");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let h_fov = args.get("h_fov").and_then(|v| v.as_f64()).unwrap_or(90.0);
    let v_fov = args.get("v_fov").and_then(|v| v.as_f64()).unwrap_or(90.0);
    crate::visual::convert_360_video(
        input, &output, input_fmt, output_fmt, width, height, h_fov, v_fov,
    )
    .unwrap_or_else(|e| e)
}

fn execute_convert_360_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let input_fmt = args
        .get("input_fmt")
        .and_then(|v| v.as_str())
        .unwrap_or("equirect");
    let output_fmt = args
        .get("output_fmt")
        .and_then(|v| v.as_str())
        .unwrap_or("flat");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let h_fov = args.get("h_fov").and_then(|v| v.as_f64()).unwrap_or(90.0);
    let v_fov = args.get("v_fov").and_then(|v| v.as_f64()).unwrap_or(90.0);
    crate::visual::convert_360_video(
        input, &output, input_fmt, output_fmt, width, height, h_fov, v_fov,
    )
    .unwrap_or_else(|e| e)
}

fn execute_fix_banding_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(1.2);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    crate::visual::fix_banding(input, &output, strength, radius).unwrap_or_else(|e| e)
}

fn execute_fix_banding_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let strength = args.get("strength").and_then(|v| v.as_f64()).unwrap_or(1.2);
    let radius = args.get("radius").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
    crate::visual::fix_banding(input, &output, strength, radius).unwrap_or_else(|e| e)
}

fn execute_apply_greyedge_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let difford = args.get("difford").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let minknorm = args.get("minknorm").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_greyedge(input, &output, difford, minknorm, sigma).unwrap_or_else(|e| e)
}

fn execute_apply_greyedge_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let difford = args.get("difford").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let minknorm = args.get("minknorm").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let sigma = args.get("sigma").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::visual::apply_greyedge(input, &output, difford, minknorm, sigma).unwrap_or_else(|e| e)
}

fn execute_apply_fade_video_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fade_type = args
        .get("fade_type")
        .and_then(|v| v.as_str())
        .unwrap_or("in");
    let start_time = args
        .get("start_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::visual::apply_fade_video(input, &output, fade_type, start_time, duration, color)
        .unwrap_or_else(|e| e)
}

fn execute_apply_fade_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let fade_type = args
        .get("fade_type")
        .and_then(|v| v.as_str())
        .unwrap_or("in");
    let start_time = args
        .get("start_time")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::visual::apply_fade_video(input, &output, fade_type, start_time, duration, color)
        .unwrap_or_else(|e| e)
}

fn execute_normalize_loudness_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let i = args.get("i").and_then(|v| v.as_f64()).unwrap_or(-23.0);
    let lra = args.get("lra").and_then(|v| v.as_f64()).unwrap_or(7.0);
    let tp = args.get("tp").and_then(|v| v.as_f64()).unwrap_or(-2.0);
    crate::audio::normalize_loudness(input, &output, i, lra, tp).unwrap_or_else(|e| e)
}

fn execute_normalize_loudness_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let i = args.get("i").and_then(|v| v.as_f64()).unwrap_or(-23.0);
    let lra = args.get("lra").and_then(|v| v.as_f64()).unwrap_or(7.0);
    let tp = args.get("tp").and_then(|v| v.as_f64()).unwrap_or(-2.0);
    crate::audio::normalize_loudness(input, &output, i, lra, tp).unwrap_or_else(|e| e)
}

fn execute_dynamic_audio_normalize_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frame_len = args
        .get("frame_len")
        .and_then(|v| v.as_u64())
        .unwrap_or(500) as u32;
    let gausssize = args.get("gausssize").and_then(|v| v.as_u64()).unwrap_or(31) as u32;
    let peak = args.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.95);
    let max_gain = args
        .get("max_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let rms = args.get("rms").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let coupling = args
        .get("coupling")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    crate::audio::dynamic_audio_normalize(
        input, &output, frame_len, gausssize, peak, max_gain, rms, coupling,
    )
    .unwrap_or_else(|e| e)
}

fn execute_dynamic_audio_normalize_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frame_len = args
        .get("frame_len")
        .and_then(|v| v.as_u64())
        .unwrap_or(500) as u32;
    let gausssize = args.get("gausssize").and_then(|v| v.as_u64()).unwrap_or(31) as u32;
    let peak = args.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.95);
    let max_gain = args
        .get("max_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let rms = args.get("rms").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let coupling = args
        .get("coupling")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    crate::audio::dynamic_audio_normalize(
        input, &output, frame_len, gausssize, peak, max_gain, rms, coupling,
    )
    .unwrap_or_else(|e| e)
}

fn execute_resample_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sample_rate = args
        .get("sample_rate")
        .and_then(|v| v.as_u64())
        .unwrap_or(44100) as u32;
    let resampler = args
        .get("resampler")
        .and_then(|v| v.as_str())
        .unwrap_or("swr");
    crate::audio::resample_audio(input, &output, sample_rate, resampler).unwrap_or_else(|e| e)
}

fn execute_resample_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sample_rate = args
        .get("sample_rate")
        .and_then(|v| v.as_u64())
        .unwrap_or(44100) as u32;
    let resampler = args
        .get("resampler")
        .and_then(|v| v.as_str())
        .unwrap_or("swr");
    crate::audio::resample_audio(input, &output, sample_rate, resampler).unwrap_or_else(|e| e)
}

fn execute_trim_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let start = args.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let end = args.get("end").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::trim_audio(input, &output, start, end, duration).unwrap_or_else(|e| e)
}

fn execute_trim_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let start = args.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let end = args.get("end").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let duration = args.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::audio::trim_audio(input, &output, start, end, duration).unwrap_or_else(|e| e)
}

fn execute_apply_crystalizer_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let i = args.get("i").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let clip = args.get("clip").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::audio::apply_crystalizer(input, &output, i, clip).unwrap_or_else(|e| e)
}

fn execute_apply_crystalizer_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let i = args.get("i").and_then(|v| v.as_f64()).unwrap_or(2.0);
    let clip = args.get("clip").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::audio::apply_crystalizer(input, &output, i, clip).unwrap_or_else(|e| e)
}

fn execute_multiband_compress_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let params = args.get("params").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::multiband_compress(input, &output, params).unwrap_or_else(|e| e)
}

fn execute_multiband_compress_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let params = args.get("params").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::multiband_compress(input, &output, params).unwrap_or_else(|e| e)
}

fn execute_apply_super_equalizer_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let bands = args.get("bands").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::apply_super_equalizer(input, &output, bands).unwrap_or_else(|e| e)
}

fn execute_apply_super_equalizer_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let bands = args.get("bands").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::apply_super_equalizer(input, &output, bands).unwrap_or_else(|e| e)
}

// PHASE I BATCH 8 EXECUTORS

fn execute_extract_alpha_channel_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::visual::extract_alpha_channel(input, &output).unwrap_or_else(|e| e)
}

fn execute_extract_alpha_channel_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::visual::extract_alpha_channel(input, &output).unwrap_or_else(|e| e)
}

fn execute_merge_alpha_channel_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let alpha = args["alpha_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::visual::merge_alpha_channel(input, alpha, &output).unwrap_or_else(|e| e)
}

fn execute_merge_alpha_channel_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let alpha = args
        .get("alpha_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::visual::merge_alpha_channel(input, alpha, &output).unwrap_or_else(|e| e)
}

fn execute_apply_framestep_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let step = args.get("step").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_framestep(input, &output, step).unwrap_or_else(|e| e)
}

fn execute_apply_framestep_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let step = args.get("step").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_framestep(input, &output, step).unwrap_or_else(|e| e)
}

fn execute_apply_swaprect_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x1 = args.get("x1").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y1 = args.get("y1").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let x2 = args.get("x2").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y2 = args.get("y2").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let w = args.get("w").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let h = args.get("h").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    crate::visual::apply_swaprect(input, &output, x1, y1, x2, y2, w, h).unwrap_or_else(|e| e)
}

fn execute_apply_swaprect_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let x1 = args.get("x1").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y1 = args.get("y1").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let x2 = args.get("x2").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let y2 = args.get("y2").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let w = args.get("w").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    let h = args.get("h").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
    crate::visual::apply_swaprect(input, &output, x1, y1, x2, y2, w, h).unwrap_or_else(|e| e)
}

fn execute_apply_fillborders_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let left = args.get("left").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let right = args.get("right").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let top = args.get("top").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let bottom = args.get("bottom").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("smear");
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::visual::apply_fillborders(input, &output, left, right, top, bottom, mode, color)
        .unwrap_or_else(|e| e)
}

fn execute_apply_fillborders_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let left = args.get("left").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let right = args.get("right").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let top = args.get("top").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let bottom = args.get("bottom").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("smear");
    let color = args
        .get("color")
        .and_then(|v| v.as_str())
        .unwrap_or("black");
    crate::visual::apply_fillborders(input, &output, left, right, top, bottom, mode, color)
        .unwrap_or_else(|e| e)
}

fn execute_apply_chromanr_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let thres = args.get("thres").and_then(|v| v.as_f64()).unwrap_or(30.0);
    let sizew = args.get("sizew").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let sizeh = args.get("sizeh").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let stepw = args.get("stepw").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let steph = args.get("steph").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_chromanr(input, &output, thres, sizew, sizeh, stepw, steph)
        .unwrap_or_else(|e| e)
}

fn execute_apply_chromanr_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let thres = args.get("thres").and_then(|v| v.as_f64()).unwrap_or(30.0);
    let sizew = args.get("sizew").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let sizeh = args.get("sizeh").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let stepw = args.get("stepw").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    let steph = args.get("steph").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_chromanr(input, &output, thres, sizew, sizeh, stepw, steph)
        .unwrap_or_else(|e| e)
}

fn execute_apply_weave_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let first_field = args
        .get("first_field")
        .and_then(|v| v.as_str())
        .unwrap_or("top");
    crate::visual::apply_weave(input, &output, first_field).unwrap_or_else(|e| e)
}

fn execute_apply_weave_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let first_field = args
        .get("first_field")
        .and_then(|v| v.as_str())
        .unwrap_or("top");
    crate::visual::apply_weave(input, &output, first_field).unwrap_or_else(|e| e)
}

fn execute_apply_interlace_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let scan = args.get("scan").and_then(|v| v.as_str()).unwrap_or("tff");
    let lowpass = args.get("lowpass").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_interlace(input, &output, scan, lowpass).unwrap_or_else(|e| e)
}

fn execute_apply_interlace_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let scan = args.get("scan").and_then(|v| v.as_str()).unwrap_or("tff");
    let lowpass = args.get("lowpass").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    crate::visual::apply_interlace(input, &output, scan, lowpass).unwrap_or_else(|e| e)
}

fn execute_denoise_audio_fft_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let noise_floor = args
        .get("noise_floor")
        .and_then(|v| v.as_f64())
        .unwrap_or(-25.0);
    let noise_reduction = args
        .get("noise_reduction")
        .and_then(|v| v.as_f64())
        .unwrap_or(12.0);
    let track_noise = args
        .get("track_noise")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::denoise_audio_fft(input, &output, noise_floor, noise_reduction, track_noise)
        .unwrap_or_else(|e| e)
}

fn execute_denoise_audio_fft_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let noise_floor = args
        .get("noise_floor")
        .and_then(|v| v.as_f64())
        .unwrap_or(-25.0);
    let noise_reduction = args
        .get("noise_reduction")
        .and_then(|v| v.as_f64())
        .unwrap_or(12.0);
    let track_noise = args
        .get("track_noise")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::denoise_audio_fft(input, &output, noise_floor, noise_reduction, track_noise)
        .unwrap_or_else(|e| e)
}

fn execute_loop_audio_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let loop_count = args.get("loop_count").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let start = args.get("start").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::audio::loop_audio(input, &output, loop_count, size, start).unwrap_or_else(|e| e)
}

fn execute_loop_audio_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let loop_count = args.get("loop_count").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let start = args.get("start").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::audio::loop_audio(input, &output, loop_count, size, start).unwrap_or_else(|e| e)
}

fn execute_apply_dc_shift_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shift = args.get("shift").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let limitergain = args
        .get("limitergain")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::audio::apply_dc_shift(input, &output, shift, limitergain).unwrap_or_else(|e| e)
}

fn execute_apply_dc_shift_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shift = args.get("shift").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let limitergain = args
        .get("limitergain")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    crate::audio::apply_dc_shift(input, &output, shift, limitergain).unwrap_or_else(|e| e)
}

fn execute_measure_dynamic_range_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::audio::measure_dynamic_range(input).unwrap_or_else(|e| e)
}

fn execute_measure_dynamic_range_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::audio::measure_dynamic_range(input).unwrap_or_else(|e| e)
}

fn execute_apply_single_eq_band_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(1000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gain = args.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("o");
    crate::audio::apply_single_eq_band(input, &output, frequency, width, gain, width_type)
        .unwrap_or_else(|e| e)
}

fn execute_apply_single_eq_band_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(1000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let gain = args.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("o");
    crate::audio::apply_single_eq_band(input, &output, frequency, width, gain, width_type)
        .unwrap_or_else(|e| e)
}

fn execute_apply_stereotools_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let balance_in = args
        .get("balance_in")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let balance_out = args
        .get("balance_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let softclip = args
        .get("softclip")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mutel = args.get("mutel").and_then(|v| v.as_bool()).unwrap_or(false);
    let muter = args.get("muter").and_then(|v| v.as_bool()).unwrap_or(false);
    let phasel = args
        .get("phasel")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let phaser = args
        .get("phaser")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("lr>lr");
    crate::audio::apply_stereotools(
        input,
        &output,
        level_in,
        level_out,
        balance_in,
        balance_out,
        softclip,
        mutel,
        muter,
        phasel,
        phaser,
        mode,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_stereotools_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let balance_in = args
        .get("balance_in")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let balance_out = args
        .get("balance_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let softclip = args
        .get("softclip")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mutel = args.get("mutel").and_then(|v| v.as_bool()).unwrap_or(false);
    let muter = args.get("muter").and_then(|v| v.as_bool()).unwrap_or(false);
    let phasel = args
        .get("phasel")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let phaser = args
        .get("phaser")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("lr>lr");
    crate::audio::apply_stereotools(
        input,
        &output,
        level_in,
        level_out,
        balance_in,
        balance_out,
        softclip,
        mutel,
        muter,
        phasel,
        phaser,
        mode,
    )
    .unwrap_or_else(|e| e)
}

fn execute_apply_asetrate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sample_rate = args
        .get("sample_rate")
        .and_then(|v| v.as_u64())
        .unwrap_or(44100) as u32;
    crate::audio::apply_asetrate(input, &output, sample_rate).unwrap_or_else(|e| e)
}

fn execute_apply_asetrate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sample_rate = args
        .get("sample_rate")
        .and_then(|v| v.as_u64())
        .unwrap_or(44100) as u32;
    crate::audio::apply_asetrate(input, &output, sample_rate).unwrap_or_else(|e| e)
}

// PHASE I BATCH 9 EXECUTORS

fn execute_scale_to_reference_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let ref_file = args["ref_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let flags = args
        .get("flags")
        .and_then(|v| v.as_str())
        .unwrap_or("bilinear");
    crate::visual::scale_to_reference(input, ref_file, &output, flags).unwrap_or_else(|e| e)
}

fn execute_scale_to_reference_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let ref_file = args.get("ref_file").and_then(|v| v.as_str()).unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let flags = args
        .get("flags")
        .and_then(|v| v.as_str())
        .unwrap_or("bilinear");
    crate::visual::scale_to_reference(input, ref_file, &output, flags).unwrap_or_else(|e| e)
}

fn execute_apply_fieldorder_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let order = args.get("order").and_then(|v| v.as_str()).unwrap_or("tff");
    crate::visual::apply_fieldorder(input, &output, order).unwrap_or_else(|e| e)
}

fn execute_apply_fieldorder_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let order = args.get("order").and_then(|v| v.as_str()).unwrap_or("tff");
    crate::visual::apply_fieldorder(input, &output, order).unwrap_or_else(|e| e)
}

fn execute_optimize_gif_palette_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(320) as u32;
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(10.0);
    let stats_mode = args
        .get("stats_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("diff");
    crate::visual::optimize_gif_palette(input, &output, width, fps, stats_mode)
        .unwrap_or_else(|e| e)
}

fn execute_optimize_gif_palette_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(320) as u32;
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(10.0);
    let stats_mode = args
        .get("stats_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("diff");
    crate::visual::optimize_gif_palette(input, &output, width, fps, stats_mode)
        .unwrap_or_else(|e| e)
}

fn execute_apply_hsv_key_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let value = args.get("value").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_hsv_key(input, &output, hue, saturation, value, similarity, blend)
        .unwrap_or_else(|e| e)
}

fn execute_apply_hsv_key_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let saturation = args
        .get("saturation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let value = args.get("value").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.1);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_hsv_key(input, &output, hue, saturation, value, similarity, blend)
        .unwrap_or_else(|e| e)
}

fn execute_apply_lut_yuv_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let y_expr = args.get("y_expr").and_then(|v| v.as_str()).unwrap_or("val");
    let u_expr = args.get("u_expr").and_then(|v| v.as_str()).unwrap_or("val");
    let v_expr = args.get("v_expr").and_then(|v| v.as_str()).unwrap_or("val");
    crate::visual::apply_lut_yuv(input, &output, y_expr, u_expr, v_expr).unwrap_or_else(|e| e)
}

fn execute_apply_lut_yuv_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let y_expr = args.get("y_expr").and_then(|v| v.as_str()).unwrap_or("val");
    let u_expr = args.get("u_expr").and_then(|v| v.as_str()).unwrap_or("val");
    let v_expr = args.get("v_expr").and_then(|v| v.as_str()).unwrap_or("val");
    crate::visual::apply_lut_yuv(input, &output, y_expr, u_expr, v_expr).unwrap_or_else(|e| e)
}

fn execute_apply_freezeframes_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let first = args.get("first").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let last = args.get("last").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let replace = args.get("replace").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::apply_freezeframes(input, &output, first, last, replace).unwrap_or_else(|e| e)
}

fn execute_apply_freezeframes_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let first = args.get("first").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let last = args.get("last").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let replace = args.get("replace").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    crate::visual::apply_freezeframes(input, &output, first, last, replace).unwrap_or_else(|e| e)
}

fn execute_draw_signal_graph_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let signal = args
        .get("signal")
        .and_then(|v| v.as_str())
        .unwrap_or("YAVG");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
    crate::visual::draw_signal_graph(input, &output, signal, width, height).unwrap_or_else(|e| e)
}

fn execute_draw_signal_graph_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let signal = args
        .get("signal")
        .and_then(|v| v.as_str())
        .unwrap_or("YAVG");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1280) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
    crate::visual::draw_signal_graph(input, &output, signal, width, height).unwrap_or_else(|e| e)
}

fn execute_measure_video_entropy_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::visual::measure_video_entropy(input).unwrap_or_else(|e| e)
}

fn execute_measure_video_entropy_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::visual::measure_video_entropy(input).unwrap_or_else(|e| e)
}

fn execute_apply_compensation_delay_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mm = args.get("mm").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cm = args.get("cm").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let m = args.get("m").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let dry = args.get("dry").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let wet = args.get("wet").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let temp = args.get("temp").and_then(|v| v.as_f64()).unwrap_or(20.0);
    crate::audio::apply_compensation_delay(input, &output, mm, cm, m, dry, wet, temp)
        .unwrap_or_else(|e| e)
}

fn execute_apply_compensation_delay_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let mm = args.get("mm").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cm = args.get("cm").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let m = args.get("m").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let dry = args.get("dry").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let wet = args.get("wet").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let temp = args.get("temp").and_then(|v| v.as_f64()).unwrap_or(20.0);
    crate::audio::apply_compensation_delay(input, &output, mm, cm, m, dry, wet, temp)
        .unwrap_or_else(|e| e)
}

fn execute_apply_earwax_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::audio::apply_earwax(input, &output).unwrap_or_else(|e| e)
}

fn execute_apply_earwax_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::audio::apply_earwax(input, &output).unwrap_or_else(|e| e)
}

fn execute_apply_allpass_filter_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.707);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("q");
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_allpass_filter(input, &output, frequency, width, width_type, mix)
        .unwrap_or_else(|e| e)
}

fn execute_apply_allpass_filter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.707);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("q");
    let mix = args.get("mix").and_then(|v| v.as_f64()).unwrap_or(1.0);
    crate::audio::apply_allpass_filter(input, &output, frequency, width, width_type, mix)
        .unwrap_or_else(|e| e)
}

fn execute_apply_highshelf_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(8000.0);
    let gain = args.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("s");
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    crate::audio::apply_highshelf(input, &output, frequency, gain, width, width_type, poles)
        .unwrap_or_else(|e| e)
}

fn execute_apply_highshelf_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(8000.0);
    let gain = args.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("s");
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    crate::audio::apply_highshelf(input, &output, frequency, gain, width, width_type, poles)
        .unwrap_or_else(|e| e)
}

fn execute_apply_lowshelf_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(120.0);
    let gain = args.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("s");
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    crate::audio::apply_lowshelf(input, &output, frequency, gain, width, width_type, poles)
        .unwrap_or_else(|e| e)
}

fn execute_apply_lowshelf_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frequency = args
        .get("frequency")
        .and_then(|v| v.as_f64())
        .unwrap_or(120.0);
    let gain = args.get("gain").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let width = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let width_type = args
        .get("width_type")
        .and_then(|v| v.as_str())
        .unwrap_or("s");
    let poles = args.get("poles").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
    crate::audio::apply_lowshelf(input, &output, frequency, gain, width, width_type, poles)
        .unwrap_or_else(|e| e)
}

fn execute_apply_surround_upmix_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let chl_out = args
        .get("chl_out")
        .and_then(|v| v.as_str())
        .unwrap_or("5.1");
    let chl_in = args
        .get("chl_in")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::apply_surround_upmix(input, &output, chl_out, chl_in, level_in, level_out)
        .unwrap_or_else(|e| e)
}

fn execute_apply_surround_upmix_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let chl_out = args
        .get("chl_out")
        .and_then(|v| v.as_str())
        .unwrap_or("5.1");
    let chl_in = args
        .get("chl_in")
        .and_then(|v| v.as_str())
        .unwrap_or("stereo");
    let level_in = args.get("level_in").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let level_out = args
        .get("level_out")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    crate::audio::apply_surround_upmix(input, &output, chl_out, chl_in, level_in, level_out)
        .unwrap_or_else(|e| e)
}

fn execute_detect_volume_levels_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    crate::audio::detect_volume_levels(input).unwrap_or_else(|e| e)
}

fn execute_detect_volume_levels_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::audio::detect_volume_levels(input).unwrap_or_else(|e| e)
}

// PHASE I BATCH 10 EXECUTORS

fn execute_stabilize_video_2pass_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shakiness = args.get("shakiness").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let accuracy = args.get("accuracy").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let smoothing = args.get("smoothing").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let zoom = args.get("zoom").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::stabilize_video_2pass(input, &output, shakiness, accuracy, smoothing, zoom)
        .unwrap_or_else(|e| e)
}

fn execute_stabilize_video_2pass_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let shakiness = args.get("shakiness").and_then(|v| v.as_u64()).unwrap_or(5) as u32;
    let accuracy = args.get("accuracy").and_then(|v| v.as_u64()).unwrap_or(15) as u32;
    let smoothing = args.get("smoothing").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let zoom = args.get("zoom").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::stabilize_video_2pass(input, &output, shakiness, accuracy, smoothing, zoom)
        .unwrap_or_else(|e| e)
}

fn execute_apply_lut_rgb_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let r_expr = args.get("r_expr").and_then(|v| v.as_str()).unwrap_or("");
    let g_expr = args.get("g_expr").and_then(|v| v.as_str()).unwrap_or("");
    let b_expr = args.get("b_expr").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::apply_lut_rgb(input, &output, r_expr, g_expr, b_expr).unwrap_or_else(|e| e)
}

fn execute_apply_lut_rgb_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let r_expr = args.get("r_expr").and_then(|v| v.as_str()).unwrap_or("");
    let g_expr = args.get("g_expr").and_then(|v| v.as_str()).unwrap_or("");
    let b_expr = args.get("b_expr").and_then(|v| v.as_str()).unwrap_or("");
    crate::visual::apply_lut_rgb(input, &output, r_expr, g_expr, b_expr).unwrap_or_else(|e| e)
}

fn execute_apply_hsvhold_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let white = args.get("white").and_then(|v| v.as_f64()).unwrap_or(0.01);
    let black = args.get("black").and_then(|v| v.as_f64()).unwrap_or(0.01);
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.01);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_hsvhold(input, &output, hue, white, black, similarity, blend)
        .unwrap_or_else(|e| e)
}

fn execute_apply_hsvhold_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let hue = args.get("hue").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let white = args.get("white").and_then(|v| v.as_f64()).unwrap_or(0.01);
    let black = args.get("black").and_then(|v| v.as_f64()).unwrap_or(0.01);
    let similarity = args
        .get("similarity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.01);
    let blend = args.get("blend").and_then(|v| v.as_f64()).unwrap_or(0.0);
    crate::visual::apply_hsvhold(input, &output, hue, white, black, similarity, blend)
        .unwrap_or_else(|e| e)
}

fn execute_convert_pixel_format_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let pix_fmt = args
        .get("pix_fmt")
        .and_then(|v| v.as_str())
        .unwrap_or("yuv420p");
    crate::visual::convert_pixel_format(input, &output, pix_fmt).unwrap_or_else(|e| e)
}

fn execute_convert_pixel_format_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let pix_fmt = args
        .get("pix_fmt")
        .and_then(|v| v.as_str())
        .unwrap_or("yuv420p");
    crate::visual::convert_pixel_format(input, &output, pix_fmt).unwrap_or_else(|e| e)
}

fn execute_apply_setsar_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sar = args.get("sar").and_then(|v| v.as_str()).unwrap_or("1/1");
    crate::visual::apply_setsar(input, &output, sar).unwrap_or_else(|e| e)
}

fn execute_apply_setsar_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sar = args.get("sar").and_then(|v| v.as_str()).unwrap_or("1/1");
    crate::visual::apply_setsar(input, &output, sar).unwrap_or_else(|e| e)
}

fn execute_apply_random_frames_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frames = args.get("frames").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
    let seed = args.get("seed").and_then(|v| v.as_i64()).unwrap_or(-1);
    crate::visual::apply_random_frames(input, &output, frames, seed).unwrap_or_else(|e| e)
}

fn execute_apply_random_frames_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let frames = args.get("frames").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
    let seed = args.get("seed").and_then(|v| v.as_i64()).unwrap_or(-1);
    crate::visual::apply_random_frames(input, &output, frames, seed).unwrap_or_else(|e| e)
}

fn execute_visualize_cqt_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let bar_h = args.get("bar_h").and_then(|v| v.as_u64()).unwrap_or(20) as u32;
    let axis_h = args.get("axis_h").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
    crate::audio::visualize_cqt(input, &output, width, height, bar_h, axis_h).unwrap_or_else(|e| e)
}

fn execute_visualize_cqt_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1920) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
    let bar_h = args.get("bar_h").and_then(|v| v.as_u64()).unwrap_or(20) as u32;
    let axis_h = args.get("axis_h").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
    crate::audio::visualize_cqt(input, &output, width, height, bar_h, axis_h).unwrap_or_else(|e| e)
}

fn execute_visualize_frequencies_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1024) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(512) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("line");
    let ascale = args.get("ascale").and_then(|v| v.as_str()).unwrap_or("log");
    crate::audio::visualize_frequencies(input, &output, width, height, mode, ascale)
        .unwrap_or_else(|e| e)
}

fn execute_visualize_frequencies_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(1024) as u32;
    let height = args.get("height").and_then(|v| v.as_u64()).unwrap_or(512) as u32;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("line");
    let ascale = args.get("ascale").and_then(|v| v.as_str()).unwrap_or("log");
    crate::audio::visualize_frequencies(input, &output, width, height, mode, ascale)
        .unwrap_or_else(|e| e)
}

fn execute_apply_audio_iir_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let zeros = args.get("zeros").and_then(|v| v.as_str()).unwrap_or("");
    let poles = args.get("poles").and_then(|v| v.as_str()).unwrap_or("");
    let gains = args.get("gains").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::apply_audio_iir(input, &output, zeros, poles, gains).unwrap_or_else(|e| e)
}

fn execute_apply_audio_iir_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let zeros = args.get("zeros").and_then(|v| v.as_str()).unwrap_or("");
    let poles = args.get("poles").and_then(|v| v.as_str()).unwrap_or("");
    let gains = args.get("gains").and_then(|v| v.as_str()).unwrap_or("");
    crate::audio::apply_audio_iir(input, &output, zeros, poles, gains).unwrap_or_else(|e| e)
}

fn execute_apply_audio_expression_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let exprs = args.get("exprs").and_then(|v| v.as_str()).unwrap_or("val");
    crate::audio::apply_audio_expression(input, &output, exprs).unwrap_or_else(|e| e)
}

fn execute_apply_audio_expression_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let exprs = args.get("exprs").and_then(|v| v.as_str()).unwrap_or("val");
    crate::audio::apply_audio_expression(input, &output, exprs).unwrap_or_else(|e| e)
}

fn execute_convert_audio_format_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sample_fmts = args
        .get("sample_fmts")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let sample_rates = args
        .get("sample_rates")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let channel_layouts = args
        .get("channel_layouts")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::audio::convert_audio_format(input, &output, sample_fmts, sample_rates, channel_layouts)
        .unwrap_or_else(|e| e)
}

fn execute_convert_audio_format_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let sample_fmts = args
        .get("sample_fmts")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let sample_rates = args
        .get("sample_rates")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let channel_layouts = args
        .get("channel_layouts")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    crate::audio::convert_audio_format(input, &output, sample_fmts, sample_rates, channel_layouts)
        .unwrap_or_else(|e| e)
}

fn execute_apply_cross_correlate_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
    let algo = args.get("algo").and_then(|v| v.as_str()).unwrap_or("fast");
    crate::audio::apply_cross_correlate(input, secondary, &output, size, algo).unwrap_or_else(|e| e)
}

fn execute_apply_cross_correlate_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
    let algo = args.get("algo").and_then(|v| v.as_str()).unwrap_or("fast");
    crate::audio::apply_cross_correlate(input, secondary, &output, size, algo).unwrap_or_else(|e| e)
}

fn execute_apply_audio_multiply_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::audio::apply_audio_multiply(input, secondary, &output).unwrap_or_else(|e| e)
}

fn execute_apply_audio_multiply_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secondary = args
        .get("secondary_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    crate::audio::apply_audio_multiply(input, secondary, &output).unwrap_or_else(|e| e)
}

fn execute_apply_audio_contrast_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let contrast = args
        .get("contrast")
        .and_then(|v| v.as_f64())
        .unwrap_or(33.0);
    crate::audio::apply_audio_contrast(input, &output, contrast).unwrap_or_else(|e| e)
}

fn execute_apply_audio_contrast_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let contrast = args
        .get("contrast")
        .and_then(|v| v.as_f64())
        .unwrap_or(33.0);
    crate::audio::apply_audio_contrast(input, &output, contrast).unwrap_or_else(|e| e)
}

fn execute_decode_hdcd_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args["output_file"].as_str().unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let disable_autoconvert = args
        .get("disable_autoconvert")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let process_stereo = args
        .get("process_stereo")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let force_pe = args
        .get("force_pe")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::decode_hdcd(
        input,
        &output,
        disable_autoconvert,
        process_stereo,
        force_pe,
    )
    .unwrap_or_else(|e| e)
}

fn execute_decode_hdcd_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = ensure_outputs_directory(output_raw);
    let disable_autoconvert = args
        .get("disable_autoconvert")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let process_stereo = args
        .get("process_stereo")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let force_pe = args
        .get("force_pe")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::audio::decode_hdcd(
        input,
        &output,
        disable_autoconvert,
        process_stereo,
        force_pe,
    )
    .unwrap_or_else(|e| e)
}

// ============================================================================
// WORKFLOW RECIPES — Executor Functions
// Multi-step chains exposed as single AI-callable tools
// ============================================================================

fn execute_youtube_ready_export_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("youtube_ready_output.mp4");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::youtube_ready_export(input, &output).unwrap_or_else(|e| e)
}

fn execute_youtube_ready_export_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("youtube_ready_output.mp4");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::youtube_ready_export(input, &output).unwrap_or_else(|e| e)
}

fn execute_podcast_cleanup_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("podcast_cleaned.wav");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::podcast_cleanup(input, &output).unwrap_or_else(|e| e)
}

fn execute_podcast_cleanup_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("podcast_cleaned.wav");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::podcast_cleanup(input, &output).unwrap_or_else(|e| e)
}

fn execute_cinematic_grade_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic_output.mp4");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::cinematic_grade(input, &output).unwrap_or_else(|e| e)
}

fn execute_cinematic_grade_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic_output.mp4");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::cinematic_grade(input, &output).unwrap_or_else(|e| e)
}

fn execute_create_gif_workflow_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("output.gif");
    let output = ensure_outputs_directory(output_raw);
    let start = args
        .get("start_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(480) as u32;
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(15.0);
    crate::workflows::create_gif(input, &output, start, duration, width, fps).unwrap_or_else(|e| e)
}

fn execute_create_gif_workflow_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("output.gif");
    let output = ensure_outputs_directory(output_raw);
    let start = args
        .get("start_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = args
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(480) as u32;
    let fps = args.get("fps").and_then(|v| v.as_f64()).unwrap_or(15.0);
    crate::workflows::create_gif(input, &output, start, duration, width, fps).unwrap_or_else(|e| e)
}

fn execute_talking_head_cleanup_claude(args: &Value) -> String {
    let input = args["input_file"].as_str().unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("talking_head_output.mp4");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::talking_head_cleanup(input, &output).unwrap_or_else(|e| e)
}

fn execute_talking_head_cleanup_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output_raw = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("talking_head_output.mp4");
    let output = ensure_outputs_directory(output_raw);
    crate::workflows::talking_head_cleanup(input, &output).unwrap_or_else(|e| e)
}

// =============================================================================
// BLENDER MCP EXECUTORS — Gemini dispatch
// =============================================================================

fn blender_client_or_err(
    ctx: &ToolExecutionContext,
) -> Result<&crate::blender_mcp_client::BlenderMCPClient, String> {
    ctx.app_state
        .blender_mcp_client
        .as_ref()
        .ok_or_else(|| "❌ BlenderMCPServer not configured. Set BLENDER_MCP_URL in .env to enable 3D rendering.".to_string())
}

async fn normalize_reference_image_url_for_blender(
    ctx: &ToolExecutionContext,
    reference_image_url: Option<&str>,
) -> Option<String> {
    let source_url = reference_image_url?.trim();
    if source_url.is_empty()
        || !(source_url.starts_with("http://") || source_url.starts_with("https://"))
    {
        return reference_image_url.map(|value| value.to_string());
    }

    let r2 = match ctx.app_state.r2_client.as_ref() {
        Some(client) => client,
        None => {
            tracing::warn!(
                "normalize_reference_image_url_for_blender: R2 not configured, using original URL"
            );
            return Some(source_url.to_string());
        }
    };

    let http = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("Mozilla/5.0 (compatible; VideoSyncBot/1.0)")
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(
                "normalize_reference_image_url_for_blender: failed to build HTTP client: {}",
                error
            );
            return Some(source_url.to_string());
        }
    };

    let response = match http.get(source_url).send().await {
        Ok(resp) => resp,
        Err(error) => {
            tracing::warn!(
                "normalize_reference_image_url_for_blender: download failed for {}: {}",
                source_url,
                error
            );
            return Some(source_url.to_string());
        }
    };

    if !response.status().is_success() {
        tracing::warn!(
            "normalize_reference_image_url_for_blender: download returned {} for {}",
            response.status(),
            source_url
        );
        return Some(source_url.to_string());
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = match response.bytes().await {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(
                "normalize_reference_image_url_for_blender: failed to read bytes for {}: {}",
                source_url,
                error
            );
            return Some(source_url.to_string());
        }
    };

    if bytes.is_empty() {
        tracing::warn!(
            "normalize_reference_image_url_for_blender: empty payload for {}",
            source_url
        );
        return Some(source_url.to_string());
    }

    let parsed_path = reqwest::Url::parse(source_url).ok().and_then(|url| {
        std::path::Path::new(url.path())
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
    });
    let ext = parsed_path
        .or_else(|| {
            if content_type.contains("png") {
                Some("png".to_string())
            } else if content_type.contains("webp") {
                Some("webp".to_string())
            } else if content_type.contains("gif") {
                Some("gif".to_string())
            } else if content_type.contains("svg") {
                Some("svg".to_string())
            } else if content_type.contains("jpeg") || content_type.contains("jpg") {
                Some("jpg".to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "jpg".to_string());

    let digest = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let hex = format!("{:x}", hasher.finalize());
        hex.chars().take(24).collect::<String>()
    };

    let key = format!("assets/reference-images/{}.{}", digest, ext);
    let local_path = format!("outputs/reference_asset_{}.{}", uuid::Uuid::new_v4(), ext);

    if let Err(error) = tokio::fs::write(&local_path, &bytes).await {
        tracing::warn!(
            "normalize_reference_image_url_for_blender: failed to write temp file {}: {}",
            local_path,
            error
        );
        return Some(source_url.to_string());
    }

    let presigned = match r2.upload(&local_path, &key).await {
        Ok(()) => r2.presign_get(&key, 7 * 24 * 3600).await,
        Err(error) => Err(error),
    };

    let _ = tokio::fs::remove_file(&local_path).await;

    match presigned {
        Ok(url) => {
            tracing::info!(
                "normalize_reference_image_url_for_blender: rehosted {} to {}",
                source_url,
                key
            );
            Some(url)
        }
        Err(error) => {
            tracing::warn!(
                "normalize_reference_image_url_for_blender: R2 upload failed for {}: {}",
                source_url,
                error
            );
            Some(source_url.to_string())
        }
    }
}

fn maybe_insert_blender_narration_args_from_gemini(
    tool_args: &mut Value,
    args: &HashMap<String, Value>,
) {
    if args
        .get("include_narration")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        tool_args["include_narration"] = Value::Bool(true);
    }

    if let Some(narration_text) = args
        .get("narration_text")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        tool_args["narration_text"] = Value::String(narration_text.to_string());
    }

    if let Some(narration_speaker) = args
        .get("narration_speaker")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        tool_args["narration_speaker"] = Value::String(narration_speaker.to_string());
    }
}

fn maybe_insert_blender_narration_args_from_claude(tool_args: &mut Value, args: &Value) {
    if args["include_narration"].as_bool().unwrap_or(false) {
        tool_args["include_narration"] = Value::Bool(true);
    }

    if let Some(narration_text) = args["narration_text"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        tool_args["narration_text"] = Value::String(narration_text.to_string());
    }

    if let Some(narration_speaker) = args["narration_speaker"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        tool_args["narration_speaker"] = Value::String(narration_speaker.to_string());
    }
}

// ── Shared Director executor ────────────────────────────────────────────────

async fn execute_run_director_impl(
    brief: &str,
    feedback: Option<&str>,
    ctx: &ToolExecutionContext,
) -> String {
    let client = match blender_client_or_err(ctx) {
        Ok(c) => c,
        Err(e) => return e,
    };

    let mut tool_args = json!({"brief": brief});
    if let Some(fb) = feedback {
        if !fb.is_empty() {
            tool_args["feedback"] = json!(fb);
        }
    }

    // Submit as async job so the caller can poll progress
    let job_id = match client.submit_job("run_director", tool_args).await {
        Ok(id) => id,
        Err(e) => return format!("❌ Director agent submit failed: {}", e),
    };

    let mut progress_events: Vec<String> = Vec::new();
    let mut final_result = String::new();

    for _ in 0..180u16 {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        let status = match client.poll_job(&job_id).await {
            Ok(s) => s,
            Err(e) => {
                return format!(
                    "❌ Director agent poll failed: {}\nProgress:\n  {}",
                    e,
                    progress_events.join("\n  ")
                );
            }
        };

        // Collect progress events
        if let Some(events) = status.get("progress_events").and_then(|v| v.as_array()) {
            for ev in events {
                if let (Some(stage), Some(msg)) = (
                    ev.get("stage").and_then(|v| v.as_str()),
                    ev.get("message").and_then(|v| v.as_str()),
                ) {
                    let entry = format!("[{}] {}", stage, msg);
                    if !progress_events.contains(&entry) {
                        progress_events.push(entry);
                    }
                }
            }
        }

        match status.get("state").and_then(|s| s.as_str()) {
            Some("completed") => {
                // The result may be a JSON string (from the handler) or a structured object
                if let Some(result_val) = status.get("result") {
                    // Try structured object first
                    if let Some(assets) = result_val.get("assets").and_then(|v| v.as_array()) {
                        let summary = result_val
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        final_result = format!(
                            "✅ Director completed: {}\nProduced {} assets.\n{}",
                            summary,
                            assets.len(),
                            serde_json::to_string_pretty(result_val).unwrap_or_default()
                        );
                    } else if let Some(s) = result_val.as_str() {
                        // Fallback: result is a JSON string (legacy format)
                        if let Ok(inner) = serde_json::from_str::<Value>(s) {
                            let summary =
                                inner.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                            let assets = inner
                                .get("assets")
                                .and_then(|v| v.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            final_result = format!(
                                "✅ Director completed: {}\nProduced {} assets.\n{}",
                                summary, assets, s
                            );
                        } else {
                            let full = format!("✅ Director result: {}", s);
                            if let Some(jid) = result_val.get("job_id").and_then(|v| v.as_str()) {
                                final_result = format!("{}\njob_id: {}", full, jid);
                            } else {
                                final_result = full;
                            }
                        }
                    } else {
                        final_result =
                            "✅ Director agent completed with no output summary.".to_string();
                    }
                }
                break;
            }
            Some("failed") | Some("error") => {
                let err_msg = status
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("director failed");
                final_result = format!(
                    "❌ Director agent failed: {}\nProgress:\n  {}",
                    err_msg,
                    progress_events.join("\n  ")
                );
                break;
            }
            _ => {} // still running
        }
    }

    if final_result.is_empty() {
        final_result = format!(
            "❌ Director agent timed out (15 min).\nProgress:\n  {}",
            progress_events.join("\n  ")
        );
    }

    // Append progress to result for visibility
    if !progress_events.is_empty() {
        final_result.push_str("\n\n— Progress Timeline —\n");
        for ev in &progress_events {
            final_result.push_str(&format!("  {}\n", ev));
        }
    }

    final_result
}

async fn execute_run_director_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let brief = args.get("brief").and_then(|v| v.as_str()).unwrap_or("");
    let feedback = args.get("feedback").and_then(|v| v.as_str());
    execute_run_director_impl(brief, feedback, ctx).await
}

/// Generic passthrough for new tools — forwards all args to BlenderMCPServer as-is.
async fn execute_run_director_claude(args: &Value, ctx: &ToolExecutionContext) -> String {
    let brief = args.get("brief").and_then(|v| v.as_str()).unwrap_or("");
    let feedback = args.get("feedback").and_then(|v| v.as_str());
    execute_run_director_impl(brief, feedback, ctx).await
}

// ── browserbase_crawl_website ────────────────────────────────────────────
// Crawls a website via BrowserBase: fetches homepage, extracts internal links,
// fetches subpages, extracts CSS design tokens. Returns combined markdown
// with page titles + URLs + CSS info + a feature tag for Qdrant vectorization.

async fn execute_browserbase_crawl_website_claude(args: &serde_json::Value) -> String {
    let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
    execute_browserbase_crawl_website_inner(url).await
}

async fn execute_browserbase_crawl_website_gemini(
    args: &HashMap<String, serde_json::Value>,
) -> String {
    let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
    execute_browserbase_crawl_website_inner(url).await
}

pub(crate) async fn execute_browserbase_crawl_website_inner(url: &str) -> String {
    if url.is_empty() {
        return "Error: 'url' parameter is required".to_string();
    }
    let full_url = if !url.starts_with("http") {
        format!("https://{url}")
    } else {
        url.to_string()
    };

    match crate::browserbase_client::crawl_website(&full_url).await {
        Ok(result) => {
            let mut output = String::new();
            output.push_str(&format!("## Crawl Results for: {}\n\n", full_url));
            if !result.css_info.is_empty() {
                output.push_str(&format!("### Design Tokens\n{}\n\n", result.css_info));
            }
            output.push_str(&format!("### Pages Found ({})\n", result.pages.len()));
            for page in &result.pages {
                output.push_str(&format!("- {} ({})\n", page.title, page.url));
            }
            output.push_str(&format!("\n### Feature Tag\n{}\n\n", result.feature_tag));
            output.push_str("### Pages Array (copy this JSON verbatim into `vectorize_crawled_content(pages=...)`)\n");
            output.push_str("```json\n");
            if let Ok(json) = serde_json::to_string_pretty(&result.pages) {
                output.push_str(&json);
            }
            output.push_str("\n```\n\n");
            output.push_str("### Full Content\n\n");
            output.push_str(&result.combined_markdown);
            output
        }
        Err(e) => {
            format!("Website crawl failed: {e}. All fetch paths failed (BrowserBase, Scrapling, direct HTTP) — check the URL.")
        }
    }
}

// ── download_asset (universal, BrowserBase + R2 cache) ───────────────────
// Downloads external assets (images, videos, audio, files) from URLs,
// caches them in R2 for reuse. Handles both direct file URLs and web pages
// (uses BrowserBase to scrape and find media assets).

fn is_direct_asset_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    let asset_extensions = [
        ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".bmp", ".tiff", ".tif", ".mp4",
        ".webm", ".mov", ".avi", ".mkv", ".m4v", ".mp3", ".wav", ".ogg", ".aac", ".flac", ".m4a",
        ".wma", ".pdf", ".zip", ".gz", ".tar", ".woff", ".woff2", ".ttf", ".otf", ".eot", ".glb",
        ".gltf", ".obj", ".fbx",
    ];
    asset_extensions.iter().any(|ext| lower.contains(ext))
}

fn get_filename_from_url(url: &str) -> &str {
    // Extract filename from URL, e.g. "logo.png" from "https://example.com/images/logo.png"
    if let Some(pos) = url.rfind('/') {
        let after_slash = &url[pos + 1..];
        // Strip query params
        if let Some(qpos) = after_slash.find('?') {
            &after_slash[..qpos]
        } else {
            after_slash
        }
    } else {
        url
    }
}

fn get_domain_from_url(url: &str) -> String {
    // Extract domain from URL, e.g. "kick.com" from "https://kick.com/brand-assets"
    let url = url
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let domain = url.split('/').next().unwrap_or("unknown");
    domain.to_lowercase()
}

fn extract_media_urls_from_html(html: &str) -> Vec<String> {
    use regex::Regex;
    let mut urls = Vec::new();

    // Extract from <img src="...">
    if let Ok(re) = Regex::new(r#"(?i)<img[^>]+src\s*=\s*"([^"]+)"#) {
        for cap in re.captures_iter(html) {
            if let Some(url) = cap.get(1) {
                let u = url.as_str().to_string();
                if !u.is_empty() && !urls.contains(&u) {
                    urls.push(u);
                }
            }
        }
        // Also match single-quoted and unquoted src attributes
        let re2 = Regex::new(r#"(?i)<img[^>]+src\s*=\s*'([^']+)"#).ok();
        if let Some(re2) = re2 {
            for cap in re2.captures_iter(html) {
                if let Some(url) = cap.get(1) {
                    let u = url.as_str().to_string();
                    if !u.is_empty() && !urls.contains(&u) {
                        urls.push(u);
                    }
                }
            }
        }
    }

    // Extract from <video src="..."> and <video><source src="...">
    if let Ok(re) = Regex::new(
        r#"(?i)(?:<video[^>]+src\s*=\s*"([^"]+)"|<source[^>]+src\s*=\s*"([^"]+)"|<video[^>]+poster\s*=\s*"([^"]+)")#) {
        for cap in re.captures_iter(html) {
            for i in 1..=3 {
                if let Some(url) = cap.get(i) {
                    let u = url.as_str().to_string();
                    if !u.is_empty() && !urls.contains(&u) {
                        urls.push(u);
                    }
                }
            }
        }
    }

    // Extract <a href="..."> for download links
    if let Ok(re) = Regex::new(r#"(?i)<a[^>]+href\s*=\s*"([^"]+)"[^>]*>(?:download|asset|file|media|logo|brand)</a>"#,
    ) {
        for cap in re.captures_iter(html) {
            if let Some(url) = cap.get(1) {
                let u = url.as_str().to_string();
                if !u.is_empty() && !urls.contains(&u) {
                    urls.push(u);
                }
            }
        }
    }

    // Also extract og:image and twitter:image meta tags
    if let Ok(re) = Regex::new(
        r#"(?i)<meta[^>]+(?:property|name)\s*=\s*"(?:og:image|twitter:image)"[^>]+content\s*=\s*"([^"]+)"#,
    ) {
        for cap in re.captures_iter(html) {
            if let Some(url) = cap.get(1) {
                let u = url.as_str().to_string();
                if !u.is_empty() && !urls.contains(&u) {
                    urls.push(u);
                }
            }
        }
    }

    // Resolve relative URLs to absolute — filter to only media-like URLs
    urls.retain(|u| u.starts_with("http://") || u.starts_with("https://") || u.starts_with("//"));

    // Prepend https: for // protocol-relative URLs
    let resolved: Vec<String> = urls
        .iter()
        .map(|u| {
            if u.starts_with("//") {
                format!("https:{}", u)
            } else {
                u.clone()
            }
        })
        .collect();

    // Deduplicate and keep only media-looking URLs
    let mut seen = std::collections::HashSet::new();
    resolved
        .into_iter()
        .filter(|u| seen.insert(u.clone()))
        .filter(|u| is_direct_asset_url(u))
        .collect()
}

fn resolve_url(html_base_url: &str, maybe_relative: &str) -> String {
    if maybe_relative.starts_with("http://") || maybe_relative.starts_with("https://") {
        return maybe_relative.to_string();
    }
    if maybe_relative.starts_with("//") {
        return format!("https:{}", maybe_relative);
    }
    // Relative path: resolve against the base URL
    let base = html_base_url.trim_end_matches('/');
    if maybe_relative.starts_with('/') {
        // Absolute path relative to domain
        let domain = get_domain_from_url(base);
        // Use the protocol from the base URL
        let protocol = if base.starts_with("https") {
            "https"
        } else {
            "http"
        };
        format!("{}://{}{}", protocol, domain, maybe_relative)
    } else {
        // Relative path
        let last_slash = base.rfind('/');
        match last_slash {
            Some(pos) => format!("{}/{}", &base[..=pos].trim_end_matches('/'), maybe_relative),
            None => format!("{}/{}", base, maybe_relative),
        }
    }
}

async fn execute_download_asset_claude(args: &Value) -> String {
    let url = args["url"].as_str().unwrap_or("");
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    execute_download_asset_inner(url, description).await
}

async fn execute_download_asset_gemini(args: &HashMap<String, Value>) -> String {
    let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    execute_download_asset_inner(url, description).await
}

async fn execute_download_asset_inner(url: &str, description: &str) -> String {
    use sha2::{Digest, Sha256};

    if url.is_empty() {
        return "❌ Error: 'url' parameter is required".to_string();
    }

    let full_url = if !url.starts_with("http") {
        format!("https://{}", url)
    } else {
        url.to_string()
    };

    let domain = get_domain_from_url(&full_url);
    let is_direct = is_direct_asset_url(&full_url);

    // Collect all asset URLs to download
    let asset_urls: Vec<String> = if is_direct {
        vec![full_url.clone()]
    } else {
        // Scrape the web page for media assets
        match crate::browserbase_client::fetch_url_raw(&full_url).await {
            Ok(Some(html)) => {
                let mut found = extract_media_urls_from_html(&html);

                // Also try markdown-based fetch as fallback for img tags in markdown
                if found.is_empty() {
                    if let Ok(Some(markdown)) =
                        crate::browserbase_client::fetch_url(&full_url).await
                    {
                        // Look for markdown image syntax: ![alt](url)
                        if let Ok(re) = regex::Regex::new(r"!\[.*?\]\(([^)]+)\)") {
                            for cap in re.captures_iter(&markdown) {
                                if let Some(url_match) = cap.get(1) {
                                    let u = url_match.as_str().to_string();
                                    if !found.contains(&u)
                                        && (u.starts_with("http://") || u.starts_with("https://"))
                                    {
                                        found.push(u);
                                    }
                                }
                            }
                        }
                        // Also look for plain URLs in markdown that end in image extensions
                        if let Ok(re) =
                            regex::Regex::new(r"https?://[^\s)]+\.(?:png|jpg|jpeg|gif|svg|webp)")
                        {
                            for cap in re.captures_iter(&markdown) {
                                let u = cap
                                    .get(0)
                                    .map(|m| m.as_str().to_string())
                                    .unwrap_or_default();
                                if !u.is_empty() && !found.contains(&u) {
                                    found.push(u);
                                }
                            }
                        }
                    }
                }

                // Resolve relative URLs
                let resolved: Vec<String> = found
                    .iter()
                    .map(|u| resolve_url(&full_url, u))
                    .filter(|u| is_direct_asset_url(u))
                    .collect();

                if resolved.is_empty() {
                    return format!(
                        "❌ No media assets found on the page. The URL '{}' appears to be a web page, \
                         but BrowserBase couldn't extract any image/video/media URLs from it. \
                         Try providing a direct URL to the asset file instead{}.",
                        full_url,
                        if !description.is_empty() {
                            format!(" (looking for: {})", description)
                        } else {
                            String::new()
                        }
                    );
                }

                // Remove duplicates
                let mut seen = std::collections::HashSet::new();
                resolved
                    .into_iter()
                    .filter(|u| seen.insert(u.clone()))
                    .collect()
            }
            Ok(None) => {
                return "❌ BrowserBase is not configured or returned no content. Set BROWSERBASE_API_KEY to enable web page scraping. You can also try providing a direct URL to the asset file instead.".to_string();
            }
            Err(e) => {
                return format!("❌ BrowserBase scraping failed: {}. Try providing a direct URL to the asset file instead.", e);
            }
        }
    };

    if asset_urls.is_empty() {
        return "❌ No assets found to download.".to_string();
    }

    // Download each asset, cache in R2
    let mut results: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let temp_dir = std::env::temp_dir();

    for asset_url in &asset_urls {
        let filename = get_filename_from_url(asset_url);
        let filename = if filename.is_empty() {
            "asset"
        } else {
            filename
        };

        // Compute cache key: sha256 of the URL
        let mut hasher = Sha256::new();
        hasher.update(asset_url.as_bytes());
        let hash_hex = format!("{:x}", hasher.finalize());
        let prefix = &hash_hex[..16];

        let ext = if let Some(dot) = filename.rfind('.') {
            &filename[dot..]
        } else {
            ".bin"
        };
        let r2_key = format!("assets/{}/{}-{}", domain, prefix, filename);

        // Check object-storage cache (R2 primary, S3 fallback)
        let r2 = match crate::storage::router_from_env().await {
            Some(c) => c,
            None => {
                errors.push(format!(
                    "Object storage not configured (R2_*) — cannot upload '{}'",
                    filename
                ));
                continue;
            }
        };

        // Check cache
        if r2.exists(&r2_key).await {
            let cached_url = match r2.presign_get(&r2_key, 604800).await {
                Ok(u) => u,
                Err(e) => {
                    errors.push(format!(
                        "Failed to get presigned URL for cached '{}': {e}",
                        filename
                    ));
                    continue;
                }
            };
            results.push(format!("✅ [CACHED] {} → {}", filename, cached_url));
            continue;
        }

        // Download to temp
        let temp_path = temp_dir.join(format!("dl_{}_{}", prefix, filename));
        let temp_str = temp_path.to_string_lossy().to_string();

        match download_file_to_path(asset_url, &temp_str).await {
            Ok(()) => {
                let uploaded_url = match r2.upload_file(&temp_str, &r2_key).await {
                    Ok(u) => u,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&temp_path).await;
                        errors.push(format!("Upload failed for '{}': {e}", filename));
                        continue;
                    }
                };
                let _ = tokio::fs::remove_file(&temp_path).await;
                results.push(format!("✅ {} → {}", filename, uploaded_url));
            }
            Err(e) => {
                errors.push(format!("Download failed for '{}': {e}", filename));
            }
        }
    }

    // Build output
    let mut output = String::new();
    if results.is_empty() && errors.is_empty() {
        output.push_str("❌ No assets were downloaded.");
    } else {
        output.push_str(&format!("## Asset Download Results\n\n"));
        output.push_str(&format!("**Source**: {}\n", full_url));
        if !description.is_empty() {
            output.push_str(&format!("**Looking for**: {}\n", description));
        }
        output.push_str(&format!("**Assets found**: {}\n\n", asset_urls.len()));

        if !results.is_empty() {
            output.push_str("### Downloaded Assets\n");
            for r in &results {
                output.push_str(&format!("- {}\n", r));
            }
            output.push('\n');
        }

        if !errors.is_empty() {
            output.push_str("### Errors\n");
            for e in &errors {
                output.push_str(&format!("- {}\n", e));
            }
        }

        output.push_str(&format!(
            "\n---\n**R2 prefix**: assets/{}/\n**Usage**: Pass these R2 URLs to FFmpeg overlay tools or reference them in your pipeline.",
            domain
        ));
    }

    output
}

// ── vectorize_crawled_content (context-aware) ────────────────────────────
// Takes a feature_tag and the pages from a crawl result, vectorizes each
// page's content into Qdrant via Gemini Embedding 2 for semantic search.

async fn execute_vectorize_crawled_content_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let feature_tag = args
        .get("feature_tag")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let pages: Vec<Value> = args
        .get("pages")
        .and_then(|v| v.as_array())
        .map(|a| a.clone())
        .unwrap_or_default();
    match tokio::time::timeout(
        Duration::from_secs(60),
        execute_vectorize_crawled_content_inner(feature_tag, &pages, &ctx.app_state),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => "Error: crawled-content vectorization timed out after 60s (Qdrant or embedding provider unavailable). Proceed with the browserbase crawl text already in your context; do not retry this tool.".to_string(),
    }
}

async fn execute_vectorize_crawled_content_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let feature_tag = args
        .get("feature_tag")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let pages: Vec<Value> = args
        .get("pages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    match tokio::time::timeout(
        Duration::from_secs(60),
        execute_vectorize_crawled_content_inner(feature_tag, &pages, &ctx.app_state),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => "Error: crawled-content vectorization timed out after 60s (Qdrant or embedding provider unavailable). Proceed with the browserbase crawl text already in your context; do not retry this tool.".to_string(),
    }
}

pub(crate) async fn execute_vectorize_crawled_content_inner(
    feature_tag: &str,
    pages: &[Value],
    app_state: &Arc<AppState>,
) -> String {
    if feature_tag.is_empty() {
        return "Error: 'feature_tag' parameter is required".to_string();
    }
    if pages.is_empty() {
        return "Error: 'pages' array is required (must be the pages from browserbase_crawl_website)".to_string();
    }

    let qdrant = match app_state.qdrant_client.as_ref() {
        Some(q) => q,
        None => return "Error: Qdrant not configured".to_string(),
    };
    // DE-GEMINI-FICATION (owner directive Nov 18 2026): crawl vectorization no
    // longer hard-requires Gemini. Provider order:
    //   1. Voyage (1024) — primary, healthy, already the chat-memory backbone
    //   2. NVIDIA nemotron (2048) — rides the healthy NIM keys
    //   3. Gemini (1536 gemini_mm) — legacy fallback, only if both above die
    let voyage = app_state.voyage_embeddings.as_ref();
    let nim = app_state.nvidia_nim_client.as_ref();
    let gemini = app_state
        .video_gemini_client
        .as_ref()
        .or(app_state.gemini_client.as_ref());
    if voyage.is_none() && nim.is_none() && gemini.is_none() {
        return "Error: no embedding provider configured (need Voyage, NIM, or Gemini)".to_string();
    }

    let mut stored = 0usize;
    let mut errors = Vec::new();

    for page in pages {
        let url = page
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let title = page
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled");
        let content = page.get("content").and_then(|v| v.as_str()).unwrap_or("");

        if content.is_empty() {
            continue;
        }

        let embed_text = format!("Title: {}\nURL: {}\n\n{}", title, url, content);
        let mut context = HashMap::new();
        context.insert("page_url".to_string(), serde_json::json!(url));
        context.insert("page_title".to_string(), serde_json::json!(title));
        context.insert(
            "crawl_time".to_string(),
            serde_json::json!(chrono::Utc::now().to_rfc3339()),
        );

        let store_result: Result<String, String> = if let Some(v) = voyage {
            qdrant
                .store_crawled_page_with_voyage(
                    feature_tag,
                    &embed_text,
                    url,
                    title,
                    context.clone(),
                    v,
                    Some(feature_tag),
                )
                .await
                .map_err(|e| e.to_string())
        } else if let Some(n) = nim {
            qdrant
                .store_crawled_page_with_nvidia(
                    feature_tag,
                    &embed_text,
                    url,
                    title,
                    context.clone(),
                    n,
                    Some(feature_tag),
                )
                .await
                .map_err(|e| e.to_string())
        } else if let Some(g) = gemini {
            qdrant
                .store_chat_memory_with_gemini2(
                    feature_tag,
                    None,
                    &embed_text,
                    url,
                    vec![],
                    context.clone(),
                    g,
                    Some(feature_tag),
                )
                .await
                .map_err(|e| e.to_string())
        } else {
            Err("no embedding provider".to_string())
        };

        match store_result {
            Ok(_) => stored += 1,
            Err(e) => errors.push(format!("{}: {}", url, e)),
        }
    }

    let mut result = format!(
        "Vectorization complete: {} pages stored with feature tag '{}'",
        stored, feature_tag
    );
    if !errors.is_empty() {
        result.push_str(&format!(
            "\nErrors ({}):\n{}",
            errors.len(),
            errors.join("\n")
        ));
    }
    result
}

// ── search_crawled_content (context-aware) ───────────────────────────────
// Searches previously vectorized crawled website content via Qdrant.
// Embeds the query with Gemini Embedding 2 and searches by feature tag.

async fn execute_search_crawled_content_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let feature_tag = args
        .get("feature_tag")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
    match tokio::time::timeout(
        Duration::from_secs(20),
        execute_search_crawled_content_inner(query, feature_tag, limit, &ctx.app_state),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => "Error: crawled-content search timed out after 20s (Qdrant or embedding provider unavailable). Proceed with the browserbase crawl text already in your context; do not retry this tool.".to_string(),
    }
}

async fn execute_search_crawled_content_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let feature_tag = args
        .get("feature_tag")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
    match tokio::time::timeout(
        Duration::from_secs(20),
        execute_search_crawled_content_inner(query, feature_tag, limit, &ctx.app_state),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => "Error: crawled-content search timed out after 20s (Qdrant or embedding provider unavailable). Proceed with the browserbase crawl text already in your context; do not retry this tool.".to_string(),
    }
}

pub(crate) async fn execute_search_crawled_content_inner(
    query: &str,
    feature_tag: &str,
    limit: usize,
    app_state: &Arc<AppState>,
) -> String {
    if query.is_empty() {
        return "Error: 'query' parameter is required".to_string();
    }
    if feature_tag.is_empty() {
        return "Error: 'feature_tag' parameter is required".to_string();
    }

    let qdrant = match app_state.qdrant_client.as_ref() {
        Some(q) => q,
        None => return "Error: Qdrant not configured".to_string(),
    };

    // DE-GEMINI-FICATION (owner directive Nov 18 2026): search in provider
    // order Voyage → NVIDIA → Gemini(gemini_mm). Pages stored before the swap
    // live under gemini_mm; new pages under voyage/nvidia. Try each in order
    // and return the first non-empty result set.
    let filter = serde_json::json!({
        "must": [
            {"key": "feature", "match": {"value": feature_tag}}
        ]
    });

    let provider_chain: [(crate::qdrant_client::EmbeddingProvider, Option<String>); 3] = [
        (crate::qdrant_client::EmbeddingProvider::Voyage, {
            app_state
                .voyage_embeddings
                .as_ref()
                .map(|_| "voyage".to_string())
        }),
        (crate::qdrant_client::EmbeddingProvider::Nvidia2048, {
            app_state
                .nvidia_nim_client
                .as_ref()
                .map(|_| "nvidia".to_string())
        }),
        (crate::qdrant_client::EmbeddingProvider::GeminiEmbedding2, {
            app_state
                .video_gemini_client
                .as_ref()
                .or(app_state.gemini_client.as_ref())
                .map(|_| "gemini_mm".to_string())
        }),
    ];

    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut last_err = String::new();
    for (provider, available) in &provider_chain {
        let Some(_tag) = available else { continue };
        let embedding = match provider {
            crate::qdrant_client::EmbeddingProvider::Voyage => {
                match app_state.voyage_embeddings.as_ref() {
                    Some(v) => match v.embed_query(query.to_string()).await {
                        Ok(e) => e,
                        Err(e) => {
                            last_err = format!("voyage: {e}");
                            continue;
                        }
                    },
                    None => continue,
                }
            }
            crate::qdrant_client::EmbeddingProvider::Nvidia2048 => {
                match app_state.nvidia_nim_client.as_ref() {
                    Some(n) => match n.embed_text(query).await {
                        Ok(e) => e,
                        Err(e) => {
                            last_err = format!("nvidia: {e}");
                            continue;
                        }
                    },
                    None => continue,
                }
            }
            crate::qdrant_client::EmbeddingProvider::GeminiEmbedding2 => {
                match app_state
                    .video_gemini_client
                    .as_ref()
                    .or(app_state.gemini_client.as_ref())
                {
                    Some(g) => match g
                        .embed_content_with_model(query, "models/gemini-embedding-2", Some(1536))
                        .await
                    {
                        Ok(e) => e,
                        Err(e) => {
                            last_err = format!("gemini_mm: {e}");
                            continue;
                        }
                    },
                    None => continue,
                }
            }
            _ => continue,
        };

        match qdrant
            .search_points(&embedding, limit, Some(&filter), *provider)
            .await
        {
            Ok(r) if !r.is_empty() => {
                results = r;
                break;
            }
            Ok(_) => continue, // empty — try the next provider (older data)
            Err(e) => {
                last_err = format!("{provider:?}: {e}");
                continue;
            }
        }
    }

    if results.is_empty() {
        if last_err.is_empty() {
            return format!("No results found for '{}' in '{}'. Make sure the content was vectorized first with vectorize_crawled_content.", query, feature_tag);
        }
        return format!("Error searching crawled content: {last_err}");
    }

    {
        let mut output = format!("Search results for '{}' ({}):\n\n", query, feature_tag);
        for (i, r) in results.iter().enumerate() {
            let score = r.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let url = r
                .get("agent_response")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let title = r
                .get("context")
                .and_then(|c| c.get("page_title"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let content = r.get("user_message").and_then(|v| v.as_str()).unwrap_or("");
            let snippet = if content.chars().count() > 500 {
                format!("{}...", content.chars().take(500).collect::<String>())
            } else {
                content.to_string()
            };
            output.push_str(&format!(
                "{}. [Score: {:.2}] {} ({})\n",
                i + 1,
                score,
                title,
                url
            ));
            if !snippet.is_empty() {
                output.push_str(&format!("   {}\n\n", snippet.replace('\n', " ")));
            }
        }
        output
    }
}

fn extract_tag_content(html: &str, tag: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let close = format!("</{}>", tag);
    let start = html.to_lowercase().find(&open)?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = html[after_open..].to_lowercase().find(&close)? + after_open;
    Some(html[after_open..end].trim().to_string())
}

fn extract_meta(html: &str, name: &str) -> Option<String> {
    crate::handlers::prospects::extract_meta_content_pub(html, name)
}

fn strip_html_tags(html: &str) -> String {
    let mut result = String::new();
    let mut in_tag = false;
    let mut last_was_space = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                if !last_was_space {
                    result.push(' ');
                    last_was_space = true;
                }
            }
            _ if !in_tag => {
                if ch.is_whitespace() {
                    if !last_was_space {
                        result.push(' ');
                        last_was_space = true;
                    }
                } else {
                    result.push(ch);
                    last_was_space = false;
                }
            }
            _ => {}
        }
    }
    result
}

// ============================================================================
// QUERY TOOL EXECUTORS — read-only DB lookups for re-editing across pipeline runs
// ============================================================================

/// Query output_videos via generated_artifacts — returns output_video-kind artifacts for the session
async fn execute_get_output_videos(_args: &Value, ctx: &ToolExecutionContext) -> String {
    let db = &ctx.app_state.db_pool;
    match sqlx::query_as::<
        _,
        (
            String,
            String,
            Option<String>,
            Option<String>,
            chrono::NaiveDateTime,
        ),
    >(
        r#"SELECT artifact_id::text, file_path, public_url, mime_type, created_at
           FROM generated_artifacts
           WHERE session_uuid = $1 AND kind = 'output_video'
           ORDER BY created_at DESC
           LIMIT 20"#,
    )
    .bind(&ctx.session_id)
    .fetch_all(db)
    .await
    {
        Ok(rows) => {
            if rows.is_empty() {
                return "ℹ️ No output videos found for this session.".to_string();
            }
            let mut result = format!("📹 Found {} output video(s):\n", rows.len());
            for (id, path, r2_url, mime, created_at) in &rows {
                let mime_str = mime.as_deref().unwrap_or("unknown");
                result.push_str(&format!(
                    "  - ID: {}, File: {}, Type: {}, Created: {}\n",
                    id,
                    path,
                    mime_str,
                    created_at.format("%Y-%m-%d %H:%M")
                ));
                if let Some(url) = r2_url {
                    result.push_str(&format!("    Cloud URL: {}\n", url));
                }
            }
            result
        }
        Err(e) => format!("❌ Database error querying output_videos: {}", e),
    }
}

/// Query generated_artifacts table — returns generated assets for the current session
async fn execute_get_generated_artifacts(_args: &Value, ctx: &ToolExecutionContext) -> String {
    let db = &ctx.app_state.db_pool;
    match sqlx::query_as::<
        _,
        (
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            chrono::NaiveDateTime,
        ),
    >(
        r#"SELECT artifact_id::text, file_path, mime_type, public_url, kind, created_at
           FROM generated_artifacts
           WHERE session_uuid = $1
           ORDER BY created_at DESC
           LIMIT 20"#,
    )
    .bind(&ctx.session_id)
    .fetch_all(db)
    .await
    {
        Ok(rows) => {
            if rows.is_empty() {
                return "ℹ️ No generated artifacts found for this session.".to_string();
            }
            let mut result = format!("📦 Found {} artifact(s):\n", rows.len());
            for (id, path, mime, url, kind, created_at) in &rows {
                let mime_str = mime.as_deref().unwrap_or("unknown");
                result.push_str(&format!(
                    "  - ID: {}, File: {}, Kind: {}, Type: {}, Created: {}\n",
                    id,
                    path,
                    kind,
                    mime_str,
                    created_at.format("%Y-%m-%d %H:%M")
                ));
                if let Some(public_url) = url {
                    result.push_str(&format!("    Public URL: {}\n", public_url));
                }
            }
            result
        }
        Err(e) => format!("❌ Database error querying generated_artifacts: {}", e),
    }
}

/// Query extracted_clips table — returns clips for the session via workflow join
async fn execute_get_extracted_clips(_args: &Value, ctx: &ToolExecutionContext) -> String {
    let db = &ctx.app_state.db_pool;
    match sqlx::query_as::<_, (i32, i32, String, Option<String>, Option<String>, chrono::NaiveDateTime)>(
        r#"SELECT ec.id, ec.clip_number, COALESCE(ec.ai_title, ''), ec.local_clip_path, ec.r2_clip_url, ec.created_at
           FROM extracted_clips ec
           JOIN clipping_jobs cj ON cj.id = ec.clipping_job_id
           JOIN generated_artifacts ga ON ga.workflow_id = cj.workflow_id
           WHERE ga.session_uuid = $1
           ORDER BY ec.clip_number ASC
           LIMIT 50"#
    )
    .bind(&ctx.session_id)
    .fetch_all(db)
    .await
    {
        Ok(rows) => {
            if rows.is_empty() {
                return "ℹ️ No extracted clips found for this session.".to_string();
            }
            let mut result = format!("🎬 Found {} extracted clip(s):\n", rows.len());
            for (id, clip_num, title, local_path, r2_url, created_at) in &rows {
                result.push_str(&format!(
                    "  - Clip #{}: ID {}, Title: \"{}\", Created: {}\n",
                    clip_num, id, title, created_at.format("%Y-%m-%d %H:%M")
                ));
                if let Some(url) = r2_url {
                    result.push_str(&format!("    Cloud URL: {}\n", url));
                } else {
                    result.push_str(&format!("    Local path: {}\n", local_path.as_deref().unwrap_or("(none)")));
                }
            }
            result
        }
        Err(e) => format!("❌ Database error querying extracted_clips: {}", e),
    }
}

async fn execute_apply_ffmpeg_filter_claude(args: &Value) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let filter_name = args
        .get("filter_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if input.is_empty() || output.is_empty() || filter_name.is_empty() {
        return "❌ Error: input_file, output_file, and filter_name are required".to_string();
    }
    let params: Vec<(String, String)> = match args.get("params") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        _ => vec![],
    };
    let param_refs: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    match crate::visual::apply_ffmpeg_filter(input, output, filter_name, &param_refs) {
        Ok(s) => s,
        Err(e) => format!("❌ apply_ffmpeg_filter failed: {}", e),
    }
}

async fn execute_apply_ffmpeg_filter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let filter_name = args
        .get("filter_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if input.is_empty() || output.is_empty() || filter_name.is_empty() {
        return "❌ Error: input_file, output_file, and filter_name are required".to_string();
    }
    let params: Vec<(String, String)> = match args.get("params") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        _ => vec![],
    };
    let param_refs: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    match crate::visual::apply_ffmpeg_filter(input, output, filter_name, &param_refs) {
        Ok(s) => s,
        Err(e) => format!("❌ apply_ffmpeg_filter failed: {}", e),
    }
}

async fn execute_apply_audio_ffmpeg_filter_claude(args: &Value) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let filter_name = args
        .get("filter_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if input.is_empty() || output.is_empty() || filter_name.is_empty() {
        return "❌ Error: input_file, output_file, and filter_name are required".to_string();
    }
    let params: Vec<(String, String)> = match args.get("params") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        _ => vec![],
    };
    let param_refs: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    match crate::visual::apply_audio_ffmpeg_filter(input, output, filter_name, &param_refs) {
        Ok(s) => s,
        Err(e) => format!("❌ apply_audio_ffmpeg_filter failed: {}", e),
    }
}

async fn execute_apply_audio_ffmpeg_filter_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let filter_name = args
        .get("filter_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if input.is_empty() || output.is_empty() || filter_name.is_empty() {
        return "❌ Error: input_file, output_file, and filter_name are required".to_string();
    }
    let params: Vec<(String, String)> = match args.get("params") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        _ => vec![],
    };
    let param_refs: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    match crate::visual::apply_audio_ffmpeg_filter(input, output, filter_name, &param_refs) {
        Ok(s) => s,
        Err(e) => format!("❌ apply_audio_ffmpeg_filter failed: {}", e),
    }
}

fn execute_export_video_claude(args: &Value) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("");
    if input.is_empty() || output.is_empty() || codec.is_empty() {
        return "❌ Error: input_file, output_file, and codec are required".to_string();
    }
    let params: Vec<(String, String)> = match args.get("params") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        _ => vec![],
    };
    let mut command = std::process::Command::new("ffmpeg");
    command.arg("-i").arg(input);
    for (k, v) in &params {
        command.arg(format!("-{k}")).arg(v);
    }
    command.arg("-c:v").arg(&codec).arg("-y").arg(output);
    match crate::utils::ffmpeg_utils::execute_ffmpeg_command(command) {
        Ok(s) => s,
        Err(e) => format!("export_video failed: {}. Hint: input/output must be LOCAL file paths (download cloud URLs to /tmp first).", e),
    }
}

fn execute_export_video_gemini(args: &HashMap<String, Value>) -> String {
    let input = args
        .get("input_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let output = args
        .get("output_file")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let codec = args.get("codec").and_then(|v| v.as_str()).unwrap_or("");
    if input.is_empty() || output.is_empty() || codec.is_empty() {
        return "❌ Error: input_file, output_file, and codec are required".to_string();
    }
    let params: Vec<(String, String)> = match args.get("params") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        _ => vec![],
    };
    let mut command = std::process::Command::new("ffmpeg");
    command.arg("-i").arg(input);
    for (k, v) in &params {
        command.arg(format!("-{k}")).arg(v);
    }
    command.arg("-c:v").arg(&codec).arg("-y").arg(output);
    match crate::utils::ffmpeg_utils::execute_ffmpeg_command(command) {
        Ok(s) => s,
        Err(e) => format!("export_video failed: {}. Hint: input/output must be LOCAL file paths (download cloud URLs to /tmp first).", e),
    }
}

async fn execute_blender_generate_scene_type_claude(args: &Value) -> String {
    let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    if prompt.is_empty() {
        return "❌ Error: prompt is required".to_string();
    }
    let params = args.get("params");
    let style = params
        .and_then(|p| p.get("style"))
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");
    let duration = params
        .and_then(|p| p.get("duration"))
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let reference_image_url = params
        .and_then(|p| p.get("reference_image_url"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let base_url = std::env::var("BLENDER_MCP_URL").unwrap_or_default();
    let api_key = std::env::var("BLENDER_MCP_API_KEY").unwrap_or_default();
    if base_url.is_empty() {
        return "❌ BlenderMCPServer not configured. Set BLENDER_MCP_URL in .env.".to_string();
    }
    let client = crate::blender_mcp_client::BlenderMCPClient::new(base_url, api_key);
    match client
        .call_tool_async(
            "blender_execute_bpy_script",
            serde_json::json!({
                "prompt": prompt,
                "style": style,
                "duration": duration,
                "reference_image_url": reference_image_url,
            }),
        )
        .await
    {
        Ok(result) => extract_url_from_async_result(&result, "Output"),
        Err(e) => format!("❌ blender_generate_scene_type failed: {}", e),
    }
}

async fn execute_blender_generate_scene_type_gemini(args: &HashMap<String, Value>) -> String {
    let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    if prompt.is_empty() {
        return "❌ Error: prompt is required".to_string();
    }
    let params = args.get("params");
    let style = params
        .and_then(|p| p.get("style"))
        .and_then(|v| v.as_str())
        .unwrap_or("cinematic");
    let duration = params
        .and_then(|p| p.get("duration"))
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let reference_image_url = params
        .and_then(|p| p.get("reference_image_url"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let base_url = std::env::var("BLENDER_MCP_URL").unwrap_or_default();
    let api_key = std::env::var("BLENDER_MCP_API_KEY").unwrap_or_default();
    if base_url.is_empty() {
        return "❌ BlenderMCPServer not configured. Set BLENDER_MCP_URL in .env.".to_string();
    }
    let client = crate::blender_mcp_client::BlenderMCPClient::new(base_url, api_key);
    match client
        .call_tool_async(
            "blender_execute_bpy_script",
            serde_json::json!({
                "prompt": prompt,
                "style": style,
                "duration": duration,
                "reference_image_url": reference_image_url,
            }),
        )
        .await
    {
        Ok(result) => extract_url_from_async_result(&result, "Output"),
        Err(e) => format!("❌ blender_generate_scene_type failed: {}", e),
    }
}

/// Extract a video/image URL from the nested JSON returned by call_tool_async.
/// call_tool_async returns Value::String("{\"video_url\": \"...\"}") — the
/// result is a JSON string containing a JSON object.  Parse it, extract the
/// URL, and return a clean success message so the pipeline node marks as
/// completed and locate_output_from_result can find the URL.
fn extract_url_from_async_result(result: &serde_json::Value, label: &str) -> String {
    let inner = result
        .as_str()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .unwrap_or_else(|| result.clone());

    let url = inner
        .get("video_url")
        .and_then(|v| v.as_str())
        .or_else(|| inner.get("image_url").and_then(|v| v.as_str()))
        .or_else(|| inner.get("narrated_video_url").and_then(|v| v.as_str()))
        .unwrap_or("");

    if !url.is_empty() {
        format!("✅ {}: {url}", label)
    } else {
        format!("✅ {} result: {}", label, result)
    }
}

// =============================================================================
// MANIM EXECUTE SCRIPT — consolidated Manim tool
// =============================================================================

/// HyperFrames CPU render (Claude version, with ctx).
/// Submits a complete HTML composition to the media-box render shim,
/// polls to completion, downloads the MP4 and uploads it to R2.
/// Returns the R2 URL. Manim stays untouched; this takes Blender's
/// GPU-bound 2D-motion slots (education + landing_page).
async fn execute_hyperframes_render_with_state_claude(
    args: &Value,
    ctx: &ToolExecutionContext,
) -> String {
    let force_regen = args
        .get("force_regenerate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut composed = String::new();
    let html = if let Some(comp) = args.get("composition").filter(|v| v.is_object()) {
        match assemble_composition(comp, ctx.workflow_id) {
            Ok(document) => {
                composed = document;
                composed.as_str()
            }
            Err(error) => return error,
        }
    } else {
        args.get("html").and_then(|v| v.as_str()).unwrap_or("")
    };
    if html.trim().is_empty() {
        return "❌ Error: provide either composition (LLM-authored fragments) or html (standalone composition)".to_string();
    }
    // Repair only the framework plumbing; ALL visuals stay model-authored.
    let html = normalize_hyperframes_html(html, ctx.workflow_id);
    let resolution = args.get("resolution").and_then(|v| v.as_str());
    let html = enforce_canvas(&html, resolution);
    // Deterministic + seek-safe: replace wall-clock randomness and ensure the
    // GSAP/Three runtime is present before the CLI check sees the document.
    let html = hf_default_css_vars(&html);
    let html = hf_strip_data_uri_css(&html);
    let html = hf_deterministic_scripts(&html);
    let html = hf_normalize_composition_root(&html, resolution);
    let html = hf_rewrite_capture_urls(html, ctx).await;
    if let Some(error) = landing_page_media_gate(&html, ctx).await {
        return error;
    }
    if let Some(error) = hyperframes_contract_error(&html) {
        return error;
    }
    // Owner policy: every media asset must be stored in a cloud bucket.
    let html = cloudify_composition_media(&html, ctx).await;
    // Inject the runtime AFTER media cloudification. If a cloudifier rewrites
    // the model's <script src=gsap> to a media URL, the shim reports
    // missing_gsap_script forever; re-asserting the CDN script here is cheap.
    let html = hf_ensure_runtime_scripts(&html);

    // CONTENT-ADDRESSED IDEMPOTENCY: a workflow can render MANY compositions
    // (one per scene). Keying the cache by stage only ("render") made every
    // scene after the first reuse scene 1, which caused render loops and
    // silent/partial outputs. Hash the HTML + resolution instead: an identical
    // retry still reuses the cached render, a different composition renders.
    let html_hash = short_hash(&format!("{}|{}", html, resolution.unwrap_or("")));
    let render_stage = format!("render:{html_hash}");
    if let Some(wid) = ctx.workflow_id {
        let qa_stage = format!("qa_fail:{html_hash}");
        if let Some((Some(reason), _, _)) =
            crate::services::workflow_artifact::WorkflowArtifact::load(
                &ctx.app_state.db_pool,
                wid,
                &qa_stage,
            )
            .await
        {
            return format!(
                "❌ This composition already failed QA: {}. Do NOT re-send the same HTML; edit the flagged scene(s) and render a CHANGED composition.",
                reason.chars().take(400).collect::<String>()
            );
        }
    }
    let composition_stage = format!("composition:{html_hash}");

    if !force_regen {
        if let Some(wid) = ctx.workflow_id {
            if let Some((composition, render_url, _meta)) =
                crate::services::workflow_artifact::WorkflowArtifact::load(
                    &ctx.app_state.db_pool,
                    wid,
                    &render_stage,
                )
                .await
            {
                if let Some(url) = render_url {
                    if presigned_url_alive(&url) {
                        tracing::info!(workflow_id = %wid, stage = %render_stage, "♻️ Reusing existing HyperFrames render");
                        return format!(
                            "♻️ Reusing existing render for THIS composition (cached) — do NOT call hyperframes_render again with the same HTML.\n\
                             Video URL: {}\n\
                             Composition HTML (stored, editable):\n{}\n\n\
                             NEXT: call add_audio(input_file=<this video URL>, audio_file=<narration.mp3>, output_file=<final.mp4>), \
                             then review_video, then submit_final_answer with the .mp4. \
                             If you need a DIFFERENT scene, send different HTML to hyperframes_render (it renders fresh).",
                            url,
                            composition.unwrap_or_else(|| "<composition not stored>".to_string())
                        );
                    }
                    tracing::warn!(workflow_id = %wid, stage = %render_stage, "cached render URL expired — re-rendering");
                }
            }
        }
    }

    let filename = args
        .get("filename")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("hyperframes.mp4");

    let client = match ctx.app_state.hyperframes_client.as_ref() {
        Some(c) => c.clone(),
        None => {
            let base_url = std::env::var("HYPERFRAMES_URL").unwrap_or_default();
            if base_url.is_empty() {
                return "❌ HyperFrames not configured. Set HYPERFRAMES_URL in .env.".to_string();
            }
            crate::hyperframes_client::HyperFramesClient::new(base_url)
        }
    };
    if let Some(message) = render_budget_exceeded(ctx).await {
        return message;
    }
    match client.render_html(&html, resolution, filename, 1800).await {
        Ok(local_path) => {
            if let Some(error) = hf_render_duration_error(&local_path, ctx).await {
                return error;
            }
            match crate::cloud_storage::upload_local_file_to_cloud(
                &local_path,
                "video/mp4",
                ctx.user_id.unwrap_or(0),
                &ctx.session_id,
                ctx.workflow_id,
                &ctx.app_state,
            )
            .await
            {
                Ok(url) => {
                    if let Some(wid) = ctx.workflow_id {
                        crate::services::workflow_artifact::WorkflowArtifact::save(
                            &ctx.app_state.db_pool, wid, &composition_stage, "html",
                            Some(&html), None, None,
                            &serde_json::json!({}),
                        ).await;
                        crate::services::workflow_artifact::WorkflowArtifact::save(
                            &ctx.app_state.db_pool, wid, &render_stage, "video_url",
                            Some(&html), Some(&url), Some("cloud"),
                            &serde_json::json!({}),
                        ).await;
                        tracing::info!(workflow_id = %wid, stage = %render_stage, "💾 Saved HyperFrames composition + render");
                    }
                    format!("✅ HyperFrames render ready for this composition: {url}")
                }
                Err(e) => format!("❌ HyperFrames render done but R2 upload failed: {e}"),
            }
        }
        Err(e) => format!("❌ hyperframes_render failed: {}. FALLBACK: Use trim_video + merge_videos to splice a partial fix. manim is disabled.", e),
    }
}

async fn execute_manim_execute_script_claude(args: &Value) -> String {
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if description.is_empty() {
        return "❌ Error: description is required".to_string();
    }
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let background = args
        .get("background")
        .and_then(|v| v.as_str())
        .unwrap_or("dark");
    let transparent = args
        .get("transparent")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let quality = args.get("quality").and_then(|v| v.as_str()).unwrap_or("m");
    let include_narration = args
        .get("include_narration")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let narration_text = args
        .get("narration_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let narration_speaker = args
        .get("narration_speaker")
        .and_then(|v| v.as_str())
        .unwrap_or("Emma");

    let base_url = std::env::var("BLENDER_MCP_URL").unwrap_or_default();
    let api_key = std::env::var("BLENDER_MCP_API_KEY").unwrap_or_default();
    if base_url.is_empty() {
        return "❌ BlenderMCPServer not configured. Set BLENDER_MCP_URL in .env.".to_string();
    }
    let client = crate::blender_mcp_client::BlenderMCPClient::new(base_url, api_key);
    match client.call_tool_async(
        "manim_execute_script",
        serde_json::json!({
            "description": description,
            "duration": duration,
            "background": background,
            "transparent": transparent,
            "quality": quality,
            "include_narration": include_narration,
            "narration_text": narration_text,
            "narration_speaker": narration_speaker,
        }),
    ).await {
        Ok(result) => extract_url_from_async_result(&result, "Output"),
        Err(e) => format!("❌ manim_execute_script failed: {}. FALLBACK: Use hyperframes_render with HTML/CSS for simple math and d3 for charts instead.", e),
    }
}

/// HyperFrames CPU render (Gemini version, with ctx). See Claude twin above.
async fn execute_hyperframes_render_with_state_gemini(
    args: &HashMap<String, Value>,
    ctx: &ToolExecutionContext,
) -> String {
    let force_regen = args
        .get("force_regenerate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut composed = String::new();
    let html = if let Some(comp) = args.get("composition").filter(|v| v.is_object()) {
        match assemble_composition(comp, ctx.workflow_id) {
            Ok(document) => {
                composed = document;
                composed.as_str()
            }
            Err(error) => return error,
        }
    } else {
        args.get("html").and_then(|v| v.as_str()).unwrap_or("")
    };
    if html.trim().is_empty() {
        return "❌ Error: provide either composition (LLM-authored fragments) or html (standalone composition)".to_string();
    }
    // Repair only the framework plumbing; ALL visuals stay model-authored.
    let html = normalize_hyperframes_html(html, ctx.workflow_id);
    let resolution = args.get("resolution").and_then(|v| v.as_str());
    let html = enforce_canvas(&html, resolution);
    // Deterministic + seek-safe: replace wall-clock randomness and ensure the
    // GSAP/Three runtime is present before the CLI check sees the document.
    let html = hf_default_css_vars(&html);
    let html = hf_strip_data_uri_css(&html);
    let html = hf_deterministic_scripts(&html);
    let html = hf_normalize_composition_root(&html, resolution);
    let html = hf_rewrite_capture_urls(html, ctx).await;
    if let Some(error) = landing_page_media_gate(&html, ctx).await {
        return error;
    }
    if let Some(error) = hyperframes_contract_error(&html) {
        return error;
    }
    // Owner policy: every media asset must be stored in a cloud bucket.
    let html = cloudify_composition_media(&html, ctx).await;
    // Inject the runtime AFTER media cloudification. If a cloudifier rewrites
    // the model's <script src=gsap> to a media URL, the shim reports
    // missing_gsap_script forever; re-asserting the CDN script here is cheap.
    let html = hf_ensure_runtime_scripts(&html);

    // Content-addressed cache (see Claude twin): one cache entry per distinct
    // HTML composition, not one per workflow.
    let html_hash = short_hash(&format!("{}|{}", html, resolution.unwrap_or("")));
    let render_stage = format!("render:{html_hash}");
    if let Some(wid) = ctx.workflow_id {
        let qa_stage = format!("qa_fail:{html_hash}");
        if let Some((Some(reason), _, _)) =
            crate::services::workflow_artifact::WorkflowArtifact::load(
                &ctx.app_state.db_pool,
                wid,
                &qa_stage,
            )
            .await
        {
            return format!(
                "❌ This composition already failed QA: {}. Do NOT re-send the same HTML; edit the flagged scene(s) and render a CHANGED composition.",
                reason.chars().take(400).collect::<String>()
            );
        }
    }
    let composition_stage = format!("composition:{html_hash}");
    if !force_regen {
        if let Some(wid) = ctx.workflow_id {
            if let Some((_comp, render_url, _meta)) =
                crate::services::workflow_artifact::WorkflowArtifact::load(
                    &ctx.app_state.db_pool,
                    wid,
                    &render_stage,
                )
                .await
            {
                if let Some(url) = render_url {
                    if presigned_url_alive(&url) {
                        return format!("♻️ Reusing existing render for THIS composition (cached) — do NOT re-send this HTML. Video URL: {}\nNEXT: add_audio, review_video, submit_final_answer. Send different HTML for a different scene.", url);
                    }
                    tracing::warn!(workflow_id = %wid, stage = %render_stage, "cached render URL expired — re-rendering");
                }
            }
        }
    }
    let filename = args
        .get("filename")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("hyperframes.mp4");

    let client = match ctx.app_state.hyperframes_client.as_ref() {
        Some(c) => c.clone(),
        None => {
            let base_url = std::env::var("HYPERFRAMES_URL").unwrap_or_default();
            if base_url.is_empty() {
                return "❌ HyperFrames not configured. Set HYPERFRAMES_URL in .env.".to_string();
            }
            crate::hyperframes_client::HyperFramesClient::new(base_url)
        }
    };
    if let Some(message) = render_budget_exceeded(ctx).await {
        return message;
    }
    match client.render_html(&html, resolution, filename, 1800).await {
        Ok(local_path) => {
            if let Some(error) = hf_render_duration_error(&local_path, ctx).await {
                return error;
            }
            match crate::cloud_storage::upload_local_file_to_cloud(
                &local_path,
                "video/mp4",
                ctx.user_id.unwrap_or(0),
                &ctx.session_id,
                ctx.workflow_id,
                &ctx.app_state,
            )
            .await
            {
                Ok(url) => {
                    if let Some(wid) = ctx.workflow_id {
                        crate::services::workflow_artifact::WorkflowArtifact::save(
                            &ctx.app_state.db_pool, wid, &composition_stage, "html",
                            Some(&html), None, None,
                            &serde_json::json!({}),
                        ).await;
                        crate::services::workflow_artifact::WorkflowArtifact::save(
                            &ctx.app_state.db_pool, wid, &render_stage, "video_url",
                            Some(&html), Some(&url), Some("cloud"),
                            &serde_json::json!({}),
                        ).await;
                        tracing::info!(workflow_id = %wid, stage = %render_stage, "💾 Saved HyperFrames composition + render");
                    }
                    format!("✅ HyperFrames render ready for this composition: {url}")
                }
                Err(e) => format!("❌ HyperFrames render done but R2 upload failed: {e}"),
            }
        }
        Err(e) => format!("❌ hyperframes_render failed: {}. FALLBACK: Use trim_video + merge_videos to splice a partial fix. manim is disabled.", e),
    }
}

async fn execute_manim_execute_script_gemini(args: &HashMap<String, Value>) -> String {
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if description.is_empty() {
        return "❌ Error: description is required".to_string();
    }
    let duration = args
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let background = args
        .get("background")
        .and_then(|v| v.as_str())
        .unwrap_or("dark");
    let transparent = args
        .get("transparent")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let quality = args.get("quality").and_then(|v| v.as_str()).unwrap_or("m");
    let include_narration = args
        .get("include_narration")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let narration_text = args
        .get("narration_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let narration_speaker = args
        .get("narration_speaker")
        .and_then(|v| v.as_str())
        .unwrap_or("Emma");

    let base_url = std::env::var("BLENDER_MCP_URL").unwrap_or_default();
    let api_key = std::env::var("BLENDER_MCP_API_KEY").unwrap_or_default();
    if base_url.is_empty() {
        return "❌ BlenderMCPServer not configured. Set BLENDER_MCP_URL in .env.".to_string();
    }
    let client = crate::blender_mcp_client::BlenderMCPClient::new(base_url, api_key);
    match client.call_tool_async(
        "manim_execute_script",
        serde_json::json!({
            "description": description,
            "duration": duration,
            "background": background,
            "transparent": transparent,
            "quality": quality,
            "include_narration": include_narration,
            "narration_text": narration_text,
            "narration_speaker": narration_speaker,
        }),
    ).await {
        Ok(result) => extract_url_from_async_result(&result, "Output"),
        Err(e) => format!("❌ manim_execute_script failed: {}. FALLBACK: Use hyperframes_render with HTML/CSS for simple math and d3 for charts instead.", e),
    }
}

// =============================================================================
// BLENDER EXECUTE BPY SCRIPT — consolidated Blender tool (Claude)
// =============================================================================
