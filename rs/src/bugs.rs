//! POST bugs: a report or a suggestion from the apps (hub.py: submit_bug, clean_jpeg, bug_images, clean_video,
//! bug_video, guess_lang, one_line). Saved into hub.db (the video beside it in bug-videos/); the mails
//! are made and sent by mail.rs.

use crate::community::now;
use base64::Engine;
use serde_json::{json, Map, Value};

const MAX_IMAGES: usize = 5;
const MAX_IMAGE_BYTES: usize = 4_000_000;
const MAX_IMAGE_SIDE: u32 = 8000;
const MAX_VIDEO_BYTES: usize = 50_000_000;
const JPEG_SOF: [u8; 13] = [0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF];
const CATEGORIES: [&str; 8] = ["crash", "ticket", "departures", "planner", "tracking", "account", "feature", "other"];

/// hub.clean
fn clean(v: Option<&Value>, limit: usize) -> String {
    match v {
        Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v).trim().chars().take(limit).collect(),
        _ => String::new(),
    }
}

/// hub.one_line: control characters become a space (titles and names end up in mail headers).
fn one_line(v: Option<&Value>, limit: usize) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for c in clean(v, limit).chars() {
        if (c as u32) < 0x20 || c as u32 == 0x7f {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out.trim().to_string()
}

/// The first of Python's str.splitlines().
fn first_line(text: &str) -> &str {
    let breaks = ['\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'];
    text.split(|c| breaks.contains(&c)).next().unwrap_or("")
}

pub fn email_ok_pub(email: &str) -> bool {
    email_ok(email)
}

fn email_ok(email: &str) -> bool {
    // ^[^@\s]+@[^@\s]+\.[^@\s]+$
    let Some((user, domain)) = email.split_once('@') else { return false };
    let bad = |s: &str| s.is_empty() || s.chars().any(|c| c == '@' || c.is_whitespace());
    if bad(user) {
        return false;
    }
    domain.char_indices().any(|(i, c)| c == '.' && i > 0 && !bad(&domain[..i]) && !bad(&domain[i + 1..]))
}

/// Rebuild a JPEG from its own segments: no APP1..APP15 or comments (EXIF with GPS...), nothing after the end marker,
/// the picture at most MAX_IMAGE_SIDE a side (hub.clean_jpeg).
pub fn clean_jpeg(blob: &[u8]) -> Result<Vec<u8>, String> {
    let damaged = || "An image is damaged".to_string();
    if !blob.starts_with(&[0xFF, 0xD8]) {
        return Err("Only JPEG images".into());
    }
    let mut out = vec![0xFF, 0xD8];
    let (mut i, mut size): (usize, Option<(u32, u32)>) = (2, None);
    loop {
        if i + 4 > blob.len() || blob[i] != 0xFF {
            return Err(damaged());
        }
        let (marker, length) = (blob[i + 1], u16::from_be_bytes([blob[i + 2], blob[i + 3]]) as usize);
        if length < 2 || i + 2 + length > blob.len() {
            return Err(damaged());
        }
        let segment = &blob[i..i + 2 + length];
        if JPEG_SOF.contains(&marker) && length >= 7 {
            size = Some((u16::from_be_bytes([segment[5], segment[6]]) as u32, u16::from_be_bytes([segment[7], segment[8]]) as u32));
        }
        if marker == 0xDA {
            let end = blob.windows(2).rposition(|w| w == [0xFF, 0xD9]);
            match (size, end) {
                (Some(_), Some(end)) if end >= i => {
                    out.extend_from_slice(&blob[i..end + 2]);
                    break;
                }
                _ => return Err(damaged()),
            }
        }
        if !((0xE1..=0xEF).contains(&marker) || marker == 0xFE) {
            out.extend_from_slice(segment);
        }
        i += 2 + length;
    }
    let (h, w) = size.unwrap();
    if !(0 < h && h <= MAX_IMAGE_SIDE && 0 < w && w <= MAX_IMAGE_SIDE) {
        return Err(format!("An image is too large (max {MAX_IMAGE_SIDE} px)"));
    }
    Ok(out)
}

/// base64.b64decode(str(value), validate=True)
fn b64(v: &Value) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(crate::model::text_of(v)).ok()
}

fn images(v: Option<&Value>) -> Result<Vec<Vec<u8>>, String> {
    let Some(v) = v.filter(|v| crate::model::truthy(Some(v))) else { return Ok(Vec::new()) };
    let Some(list) = v.as_array().filter(|l| l.len() <= MAX_IMAGES) else { return Err(format!("At most {MAX_IMAGES} images")) };
    let mut out = Vec::new();
    for value in list {
        let blob = b64(value).ok_or("An image could not be read")?;
        if blob.len() > MAX_IMAGE_BYTES {
            return Err("An image is too large (max 4 MB)".into());
        }
        out.push(clean_jpeg(&blob)?);
    }
    Ok(out)
}

/// An MP4 or QuickTime video: every box whole and filling the file; the boxes with the recording's details become
/// zeroed "free" boxes of the same size (hub.clean_video). (mime, cleaned bytes).
pub fn clean_video(blob: &[u8]) -> Result<(&'static str, Vec<u8>), String> {
    fn walk(data: &mut [u8], start: usize, end: usize, depth: u32) -> Result<(), String> {
        let damaged = || "The video is damaged".to_string();
        let mut i = start;
        while i < end {
            if i + 8 > end {
                return Err(damaged());
            }
            let mut size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as u64;
            let kind: [u8; 4] = data[i + 4..i + 8].try_into().unwrap();
            let mut head = 8u64;
            if size == 1 {
                if i + 16 > end {
                    return Err(damaged());
                }
                size = u64::from_be_bytes(data[i + 8..i + 16].try_into().unwrap());
                head = 16;
            } else if size == 0 && depth == 0 {
                size = (end - i) as u64;
            }
            if size < head || i as u64 + size > end as u64 {
                return Err(damaged());
            }
            let (head, size) = (head as usize, size as usize);
            if [b"udta", b"meta", b"uuid", b"XMP_"].contains(&&kind) {
                data[i + 4..i + 8].copy_from_slice(b"free");
                data[i + head..i + size].fill(0);
            } else if [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts"].contains(&&kind) && depth < 8 {
                walk(data, i + head, i + size, depth + 1)?;
            }
            i += size;
        }
        Ok(())
    }
    let mut data = blob.to_vec();
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return Err("Only MP4 or MOV videos".into());
    }
    let brand: [u8; 4] = data[8..12].try_into().unwrap();
    let n = data.len();
    walk(&mut data, 0, n, 0)?;
    Ok((if &brand == b"qt  " { "video/quicktime" } else { "video/mp4" }, data))
}

fn video(v: Option<&Value>) -> Result<Option<(&'static str, Vec<u8>)>, String> {
    let Some(v) = v.filter(|v| crate::model::truthy(Some(v))) else { return Ok(None) };
    let blob = b64(v).ok_or("The video could not be read")?;
    if blob.len() > MAX_VIDEO_BYTES {
        return Err("The video is too large (max 50 MB)".into());
    }
    clean_video(&blob).map(Some)
}

/// The app or web says its language; older versions in the logs header; else the text (hub.guess_lang).
fn guess_lang(data: &Map<String, Value>, logs: &str, text: &str) -> &'static str {
    let said: String = match data.get("language") {
        Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v).to_lowercase().chars().take(2).collect(),
        _ => String::new(),
    };
    if said == "sk" || said == "en" {
        return if said == "sk" { "sk" } else { "en" };
    }
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    let (lang, accents, words) = RE.get_or_init(|| {
        (regex::Regex::new(r"\blanguage (sk|en)\b").unwrap(), regex::Regex::new("[áäčďéíĺľňóôŕšťúýž]").unwrap(), regex::Regex::new(r"[a-z']+").unwrap())
    });
    let head: String = logs.chars().take(2000).collect();
    if let Some(m) = lang.captures(&head) {
        return if &m[1] == "sk" { "sk" } else { "en" };
    }
    let lower = text.to_lowercase();
    if accents.is_match(&lower) {
        return "sk";
    }
    let english = ["the", "is", "are", "isn't", "it's", "there's", "and", "when", "with", "this", "that", "in", "of", "both", "same", "doesn't", "don't",
                   "not", "app", "bus", "time", "notification", "from", "there", "it", "but"];
    let found: std::collections::HashSet<&str> = words.find_iter(&lower).map(|m| m.as_str()).collect();
    if english.iter().filter(|w| found.contains(*w)).count() >= 2 { "en" } else { "sk" }
}

/// POST bugs (hub.submit_bug). allow: the 10-an-hour limit per IP. Returns (status, body, new bug id).
pub fn submit(raw: &[u8], allow: &mut dyn FnMut(&str, &str) -> bool, ip: &str) -> Result<(u16, Value, Option<i64>), String> {
    if !allow("bug", ip) {
        return Ok((429, json!({"error": "Too many reports, try again later"}), None));
    }
    let data = crate::writes::body(raw, 90_000_000)?;
    if data.get("consent") != Some(&Value::Bool(true)) {
        return Ok((400, json!({"error": "Consent is required"}), None));
    }
    let kind = match data.get("kind").and_then(Value::as_str) { Some("feature") => "feature", _ => "bug" };
    let description = clean(data.get("description"), 10_000);
    let logs = if kind == "bug" { clean(data.get("logs"), 1_000_000) } else { String::new() };
    let email = one_line(data.get("email"), 200);
    let mut title = one_line(data.get("title"), 140);
    if kind == "feature" && description.is_empty() && title.is_empty() {
        return Ok((400, json!({"error": "Describe your idea"}), None));
    }
    if kind == "bug" && description.is_empty() && logs.is_empty() {
        return Ok((400, json!({"error": "Describe the problem or attach logs"}), None));
    }
    if title.is_empty() {
        title = one_line(Some(&json!(first_line(&description))), 80);
    }
    if title.is_empty() {
        let platform = one_line(data.get("platform"), 20);
        title = format!("Logs from {}", if platform.is_empty() { "app" } else { &platform });
    }
    if !email.is_empty() && !email_ok(&email) {
        return Ok((400, json!({"error": "Email address looks wrong"}), None));
    }
    let category = if kind == "feature" {
        "feature".to_string()
    } else {
        data.get("category").and_then(Value::as_str).filter(|c| CATEGORIES.contains(c)).unwrap_or("other").to_string()
    };
    let shots = images(data.get("images"))?;
    let film = video(data.get("video"))?;
    let lang = guess_lang(&data, &logs, &format!("{title} {description}"));
    let t = now();
    let mut id = 0i64;
    crate::community::write(|c| {
        c.execute(
            "INSERT INTO bugs(created_at, updated_at, status, category, title, description, name, email, platform, app_version, device, logs, consent_at, kind, lang)
             VALUES (?1,?2,'new',?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            rusqlite::params![t, t, category, title, description, one_line(data.get("name"), 120), email, one_line(data.get("platform"), 20),
                              with_code(&one_line(data.get("appVersion"), 40), data.get("versionCode"), &logs), one_line(data.get("device"), 200), logs, t, kind, lang],
        )?;
        id = c.last_insert_rowid();
        for blob in &shots {
            c.execute("INSERT INTO bug_images(bug_id, created_at, mime, data) VALUES (?1,?2,'image/jpeg',?3)", rusqlite::params![id, t, blob])?;
        }
        let mut note = "Report received".to_string();
        if !shots.is_empty() {
            note += &format!(" with {} image(s)", shots.len());
        }
        if film.is_some() {
            note += if !shots.is_empty() { " and a video" } else { " with a video" };
        }
        if !email.is_empty() {
            note += ", confirmation sent to reporter";
        }
        c.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body) VALUES (?1,?2,'system','',?3)", rusqlite::params![id, t, note])?;
        Ok(())
    })?;
    if let Some((mime, bytes)) = film {
        let dir = std::path::Path::new(&crate::community::db_path()).with_file_name("bug-videos");
        let _ = std::fs::create_dir(&dir);
        std::fs::write(dir.join(format!("{id}.{}", if mime == "video/quicktime" { "mov" } else { "mp4" })), bytes).map_err(|e| e.to_string())?;
    }
    crate::admin::publish("bugs");
    Ok((201, json!({"id": id, "code": format!("EM-{id:04}")}), Some(id)))
}

/// "2.20.0" -> "2.20.0 (54)": the build's version code, sent as versionCode or read from the log's first line
/// ("testEM 2.20.0 (54) on ..."), so reports from two builds of one version can be told apart.
pub fn with_code(version: &str, code: Option<&Value>, logs: &str) -> String {
    if version.is_empty() || version.contains('(') {
        return version.to_string();
    }
    let code = code.and_then(Value::as_i64).map(|c| c.to_string()).or_else(|| {
        let line = logs.lines().next()?;
        let rest = &line[line.find(&format!(" {version} ("))? + version.len() + 3..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty() && rest[digits.len()..].starts_with(')')).then_some(digits)
    });
    code.map_or_else(|| version.to_string(), |c| format!("{version} ({c})"))
}

pub fn one_line_pub(v: Option<&Value>, limit: usize) -> String {
    one_line(v, limit)
}

pub fn images_pub(v: Option<&Value>) -> Result<Vec<Vec<u8>>, String> {
    images(v)
}

#[cfg(test)]
mod version_code_tests {
    use super::with_code;
    use serde_json::json;

    #[test]
    fn adds_the_build_code() {
        assert_eq!(with_code("2.20.0", None, "testEM 2.20.0 (54) on samsung SM-S928B
..."), "2.20.0 (54)");
        assert_eq!(with_code("2.20.0", Some(&json!(55)), ""), "2.20.0 (55)");
        assert_eq!(with_code("2.20.0", None, "no header"), "2.20.0");
        assert_eq!(with_code("2.20.0 (54)", Some(&json!(55)), ""), "2.20.0 (54)");
        assert_eq!(with_code("web 2.20.0", None, ""), "web 2.20.0");
    }
}
