use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;
use tauri::State;
use tracing::instrument;

#[derive(Debug, Serialize)]
pub struct NoteExportResult {
    pub path: String,
    pub images: usize,
    pub missing: Vec<String>,
}

fn is_remote_or_data(src: &str) -> bool {
    src.starts_with("http://")
        || src.starts_with("https://")
        || src.starts_with("data:")
        || src.starts_with("asset:")
        || src.starts_with("blob:")
}

fn resolve_image(src: &str, attachments_dir: &Path) -> Option<PathBuf> {
    let raw = src.trim().trim_matches('<').trim_matches('>');
    if raw.is_empty() || is_remote_or_data(raw) { return None; }
    // Markdown/HTML attribute values arrive URI-encoded by the webview
    // (notably every Windows backslash as %5C). Decode the separators before
    // deciding whether this is an absolute path.
    let decoded = raw
        .replace("%20", " ")
        .replace("%5C", "\\")
        .replace("%5c", "\\")
        .replace("%2F", "/")
        .replace("%2f", "/")
        .replace("%3A", ":")
        .replace("%3a", ":");
    let p = PathBuf::from(&decoded);
    if p.is_absolute() { return p.exists().then_some(p); }
    let mut rel = decoded.as_str();
    if let Some(rest) = rel.strip_prefix("attachments/") { rel = rest; }
    if let Some(rest) = rel.strip_prefix("blobs/") { rel = rest; }
    let candidate = attachments_dir.join(rel);
    candidate.exists().then_some(candidate)
}

fn encode_url_path(path: &str) -> String {
    let mut out = String::new();
    for (i, part) in path.split('/').enumerate() {
        if i > 0 { out.push('/'); }
        for b in part.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
                out.push(*b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn unique_name(name: &str, used: &mut HashMap<String, usize>) -> String {
    let safe = name.rsplit(['/', '\\']).next().unwrap_or("image");
    let safe = safe.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    let n = used.entry(safe.clone()).or_insert(0);
    *n += 1;
    if *n == 1 { safe } else {
        let p = Path::new(&safe);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
        if ext.is_empty() { format!("{stem}-{}", *n) } else { format!("{stem}-{}.{ext}", *n) }
    }
}

fn folder_for(target: &Path) -> PathBuf {
    let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("note");
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let mut p = parent.join(format!("{stem}.assets"));
    let mut n = 2;
    while p.exists() {
        p = parent.join(format!("{stem}.assets-{n}"));
        n += 1;
    }
    p
}

fn rewrite_images(markdown: &str, assets_dir: &Path, attachments_dir: &Path) -> (String, Vec<PathBuf>, Vec<String>) {
    let mut copied: Vec<PathBuf> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut used: HashMap<String, usize> = HashMap::new();
    let mut mapping: HashMap<String, String> = HashMap::new();
    let folder = assets_dir.file_name().and_then(|s| s.to_str()).unwrap_or("assets").to_string();

    let md_re = Regex::new(r#"(!\[[^\]]*\]\()([^)]+)(\))"#).expect("md image regex");
    let mut out = md_re.replace_all(markdown, |caps: &regex::Captures| {
        let src = caps[2].trim();
        // A Markdown destination may contain spaces. Only strip an optional
        // trailing quoted title (`path "title"`); keep the rest intact.
        let (path_part, explicit_title) = if let Some(pos) = src.rfind(" \"") {
            (&src[..pos], Some(&src[pos + 1..]))
        } else {
            (src, None)
        };
        if let Some(actual) = resolve_image(path_part, attachments_dir) {
            let entry = mapping.entry(path_part.to_string()).or_insert_with(|| {
                let name = unique_name(&actual.file_name().and_then(|s| s.to_str()).unwrap_or("image"), &mut used);
                let dest = assets_dir.join(&name);
                if fs::copy(&actual, &dest).is_ok() { copied.push(dest); }
                name
            });
            let title = explicit_title.map(|t| format!(" {t}")).unwrap_or_default();
            format!("{}{}{}{}", &caps[1], format!("./{}", encode_url_path(&format!("{}/{}", folder, entry))), title, &caps[3])
        } else {
            if !is_remote_or_data(path_part) { missing.push(path_part.to_string()); }
            caps[0].to_string()
        }
    }).to_string();

    let html_re = Regex::new(r#"(<img\b[^>]*\bsrc\s*=\s*["'])([^"']+)(["'])"#).expect("html image regex");
    out = html_re.replace_all(&out, |caps: &regex::Captures| {
        let src = caps[2].trim();
        if let Some(actual) = resolve_image(src, attachments_dir) {
            let entry = mapping.entry(src.to_string()).or_insert_with(|| {
                let name = unique_name(&actual.file_name().and_then(|s| s.to_str()).unwrap_or("image"), &mut used);
                let dest = assets_dir.join(&name);
                if fs::copy(&actual, &dest).is_ok() { copied.push(dest); }
                name
            });
            format!("{}{}{}", &caps[1], format!("./{}", encode_url_path(&format!("{}/{}", folder, entry))), &caps[3])
        } else {
            caps[0].to_string()
        }
    }).to_string();

    (out, copied, missing)
}

/// Read a local attachment as a data URL for self-contained HTML export.
#[tauri::command]
#[instrument(skip(state))]
pub async fn note_export_image_data_url(
    state: State<'_, crate::AppState>,
    src: String,
    attachments_dir: String,
) -> Result<String, String> {
    use base64::Engine;
    let base = if attachments_dir.trim().is_empty() {
        state.app_data_dir.clone()
    } else {
        PathBuf::from(&attachments_dir)
    };
    let path = resolve_image(&src, &base)
        .ok_or_else(|| format!("图片不存在: {src}"))?;
    let bytes = fs::read(&path).map_err(|e| e.to_string())?;
    let mime = match path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => "image/png",
    };
    Ok(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// Export a note as Markdown + a sibling assets folder, or as a zip bundle.
#[tauri::command]
#[instrument(skip(state))]
pub async fn note_export_bundle(
    state: State<'_, crate::AppState>,
    target: String,
    markdown: String,
    attachments_dir: String,
    zip: bool,
) -> Result<NoteExportResult, String> {
    let target_path = PathBuf::from(&target);
    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let attachments = if attachments_dir.trim().is_empty() {
        state.app_data_dir.clone()
    } else {
        PathBuf::from(attachments_dir)
    };
    let assets_dir = folder_for(&target_path);
    fs::create_dir_all(&assets_dir).map_err(|e| e.to_string())?;
    let (rewritten, copied, missing) = rewrite_images(&markdown, &assets_dir, &attachments);

    if zip {
        let file = fs::File::create(&target_path).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let md_name = format!("{}.md", target_path.file_stem().and_then(|s| s.to_str()).unwrap_or("note"));
        zip.start_file(md_name, opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(rewritten.as_bytes()).map_err(|e| e.to_string())?;
        for p in &copied {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("image");
            zip.start_file(format!("{}/{}", assets_dir.file_name().and_then(|s| s.to_str()).unwrap_or("assets"), name), opts)
                .map_err(|e| e.to_string())?;
            let bytes = fs::read(p).map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
        zip.finish().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&assets_dir);
    } else {
        let md_path = if target_path.extension().and_then(|s| s.to_str()) == Some("md") {
            target_path.clone()
        } else { target_path.with_extension("md") };
        fs::write(&md_path, rewritten).map_err(|e| e.to_string())?;
        if copied.is_empty() { let _ = fs::remove_dir_all(&assets_dir); }
    }

    Ok(NoteExportResult {
        path: target_path.to_string_lossy().to_string(),
        images: copied.len(),
        missing,
    })
}
