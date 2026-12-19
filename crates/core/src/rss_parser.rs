use crate::contract::{HeaderMap, RssFeedItem, RssSource, RssSourceMode};
use crate::error::{CoreError, CoreResult};
use crate::extractor::{ExtractMediaOptions, extract_media};
use crate::http::{global_http_client, sha256_hex};
use chrono::DateTime;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use url::Url;

pub const MAX_FEED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_ITEMS_PER_SOURCE: usize = 50_000;
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
const COVER_FETCH_TIMEOUT_SECS: u64 = 15;
const RSS_DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const FETCH_TIMEOUT_SECS: u64 = 25;
const MAX_REDIRECTS: usize = 5;

static MEDIA_EXT_RX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(?:m3u8|mp4|mkv|mov|m4v|avi|flv|webm|wmv|ts|m4s|mp3|wav|ogg|m4a|aac|flac|opus|weba|vtt|srt|ass|ssa)(?:\?|$|#)").unwrap()
});
static STATIC_ASSET_RX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(?:css|js|mjs|cjs|png|jpe?g|gif|webp|svg|ico|woff2?|ttf|eot|map|json|xml)$")
        .unwrap()
});

#[derive(Debug, Clone)]
pub struct ParsedFeedItem {
    pub guid: String,
    pub title: String,
    pub link: String,
    pub enclosure_url: String,
    pub enclosure_length: u64,
    pub pub_date: i64,
    pub pub_date_text: String,
    pub tags: Vec<String>,
    pub authors: Vec<String>,
    pub cover_url: String,
}

#[derive(Debug, Clone)]
pub struct ParsedFeedResult {
    pub feed_title: String,
    pub items: Vec<ParsedFeedItem>,
    pub resolved_url: String,
}

#[derive(Debug, Clone)]
pub struct FetchFeedOptions {
    pub url: String,
    pub mode: RssSourceMode,
    pub item_pattern: String,
    pub referer: String,
    pub cookies: String,
    pub user_agent: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedRssMedia {
    pub media_url: String,
    pub page_url: String,
    pub title: String,
    pub referer: String,
    pub headers: HeaderMap,
}

pub fn decode_xml_entities(text: &str) -> String {
    static RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(#x?[0-9a-fA-F]+|amp|lt|gt|quot|apos|#39|nbsp);").unwrap());
    RX.replace_all(text, |caps: &regex::Captures| {
        let ent = &caps[1];
        match ent {
            "amp" => "&".to_string(),
            "lt" => "<".to_string(),
            "gt" => ">".to_string(),
            "quot" => "\"".to_string(),
            "apos" | "#39" => "'".to_string(),
            "nbsp" => " ".to_string(),
            _ => {
                let code =
                    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok()
                    } else if let Some(dec) = ent.strip_prefix('#') {
                        dec.parse::<u32>().ok()
                    } else {
                        None
                    };
                if let Some(c) = code.and_then(|n| if n > 0 { char::from_u32(n) } else { None }) {
                    c.to_string()
                } else {
                    caps[0].to_string()
                }
            }
        }
    })
    .into_owned()
}

pub fn strip_cdata(raw: &str) -> String {
    static RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<!\[CDATA\[([\s\S]*?)\]\]>").unwrap());
    RX.replace_all(raw, "$1").trim().to_string()
}

fn is_xml_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn extract_xml_tag(block: &str, tag: &str) -> String {
    let bytes = block.as_bytes();
    let tag_bytes = tag.as_bytes();
    if tag_bytes.is_empty() || bytes.len() < tag_bytes.len() + 2 {
        return String::new();
    }
    let mut i = 0;
    while i + tag_bytes.len() + 1 < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            return String::new();
        };
        let open_pos = i + rel;
        let name_start = open_pos + 1;
        let name_end = name_start + tag_bytes.len();
        if name_end < bytes.len()
            && bytes[name_start..name_end].eq_ignore_ascii_case(tag_bytes)
            && (bytes[name_end].is_ascii_whitespace()
                || matches!(bytes[name_end], b'>' | b'/'))
        {
            let mut j = name_end;
            let mut quote = 0u8;
            while j < bytes.len() {
                let b = bytes[j];
                if quote != 0 {
                    if b == quote {
                        quote = 0;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = b;
                } else if b == b'>' {
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                return String::new();
            }
            let mut back = j;
            while back > name_end && bytes[back - 1].is_ascii_whitespace() {
                back -= 1;
            }
            if back > name_end && bytes[back - 1] == b'/' {
                i = j + 1;
                continue;
            }
            let content_start = j + 1;
            let mut k = content_start;
            while k < bytes.len() {
                if bytes[k..].starts_with(b"<![CDATA[") {
                    if let Some(cd_rel) = find_subslice(&bytes[k + 9..], b"]]>") {
                        k = k + 9 + cd_rel + 3;
                        continue;
                    }
                    return String::new();
                }
                if bytes[k] == b'<'
                    && k + 2 + tag_bytes.len() < bytes.len()
                    && bytes[k + 1] == b'/'
                    && bytes[k + 2..k + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
                {
                    let mut close_idx = k + 2 + tag_bytes.len();
                    while close_idx < bytes.len() && bytes[close_idx].is_ascii_whitespace() {
                        close_idx += 1;
                    }
                    if close_idx < bytes.len() && bytes[close_idx] == b'>' {
                        let inner = &block[content_start..k];
                        return if inner.contains("<![CDATA[") {
                            decode_xml_entities(&strip_cdata(inner)).trim().to_string()
                        } else {
                            decode_xml_entities(inner).trim().to_string()
                        };
                    }
                }
                k += 1;
            }
            return String::new();
        }
        i = open_pos + 1;
    }
    String::new()
}

fn parse_attr(attrs: &str, name: &str) -> String {
    let bytes = attrs.as_bytes();
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty() {
        return String::new();
    }
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && is_xml_name_byte(bytes[i]) {
            i += 1;
        }
        let name_end = i;
        if name_start == name_end {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let (val_start, val_end) = if i < bytes.len()
                && (bytes[i] == b'"' || bytes[i] == b'\'')
            {
                let quote = bytes[i];
                i += 1;
                let vs = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let ve = i;
                if i < bytes.len() {
                    i += 1;
                }
                (vs, ve)
            } else {
                let vs = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'"' | b'\'' | b'=' | b'<' | b'>' | b'`')
                {
                    i += 1;
                }
                (vs, i)
            };
            if bytes[name_start..name_end].eq_ignore_ascii_case(name_bytes) {
                return decode_xml_entities(attrs[val_start..val_end].trim());
            }
        }
    }
    String::new()
}

fn resolve_http_url(raw: &str, base: &str) -> String {
    let clean = decode_xml_entities(raw.trim())
        .trim_end_matches('\\')
        .to_string();
    if clean.is_empty() {
        return String::new();
    }
    let Ok(base_url) = Url::parse(base) else {
        return String::new();
    };
    let Ok(u) = base_url.join(&clean) else {
        return String::new();
    };
    if matches!(u.scheme(), "http" | "https") {
        u.to_string()
    } else {
        String::new()
    }
}

pub fn parse_pub_date(raw: &str) -> i64 {
    let text = raw.trim();
    if text.is_empty() {
        return 0;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(text) {
        return dt.timestamp_millis().max(0);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return dt.timestamp_millis().max(0);
    }
    // Common fallback formats: YYYY-MM-DD HH:MM:SS or YYYY-MM-DD
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S") {
        return ndt.and_utc().timestamp_millis().max(0);
    }
    if let Ok(nd) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return ndt.and_utc().timestamp_millis().max(0);
        }
    }
    0
}

fn extract_tags_from_block(block: &str, description: &str) -> Vec<String> {
    static TAG_STRIP_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static WS_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    static CAT_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<category\b([^>]*)>([\s\S]*?)</category>").unwrap());
    static CAT_SELF_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<category\b([^>]*)/>").unwrap());
    static SPLIT_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[/,，、|]+").unwrap());

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_tag = |raw: &str| {
        let stripped = TAG_STRIP_RX.replace_all(raw, " ");
        let decoded = decode_xml_entities(&stripped);
        let clean = WS_RX.replace_all(&decoded, " ").trim().to_string();
        let lower = clean.to_ascii_lowercase();
        if clean.is_empty()
            || clean.chars().count() > 40
            || lower.starts_with("http://")
            || lower.starts_with("https://")
        {
            return;
        }
        let key = clean.to_lowercase();
        if seen.insert(key) {
            out.push(clean);
        }
    };

    for caps in CAT_RX.captures_iter(block) {
        let inner = if caps[2].contains("<![CDATA[") {
            strip_cdata(&caps[2])
        } else {
            caps[2].to_string()
        };
        let term = parse_attr(&caps[1], "term");
        if !inner.trim().is_empty() {
            push_tag(&inner);
        } else if !term.is_empty() {
            push_tag(&term);
        }
    }
    for caps in CAT_SELF_RX.captures_iter(block) {
        let term = parse_attr(&caps[1], "term");
        if !term.is_empty() {
            push_tag(&term);
        }
    }

    let plain_desc = WS_RX
        .replace_all(
            &decode_xml_entities(&TAG_STRIP_RX.replace_all(description, " ")),
            " ",
        )
        .trim()
        .to_string();
    let desc_lower = plain_desc.to_ascii_lowercase();
    if !plain_desc.is_empty()
        && plain_desc.chars().count() <= 240
        && !desc_lower.starts_with("source: http:")
        && !desc_lower.starts_with("source: https:")
        && !desc_lower.starts_with("source:http:")
        && !desc_lower.starts_with("source:https:")
    {
        for part in SPLIT_RX.split(&plain_desc) {
            push_tag(part);
        }
    }

    out.truncate(15);
    out
}

fn extract_authors_from_block(block: &str, title: &str, description: &str) -> Vec<String> {
    static CREATOR_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:dc:creator|creator|itunes:author)\b[^>]*>([\s\S]*?)</(?:dc:creator|creator|itunes:author)>").unwrap()
    });
    static AUTHOR_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<author\b[^>]*>([\s\S]*?)</author>").unwrap());
    static NAME_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<name\b[^>]*>([\s\S]*?)</name>").unwrap());
    static TAG_STRIP_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static SPLIT_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[,，、;/|]+").unwrap());

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_author = |raw: &str, out: &mut Vec<String>| {
        let decoded = decode_xml_entities(&strip_cdata(raw));
        let stripped = TAG_STRIP_RX.replace_all(&decoded, " ");
        for part in SPLIT_RX.split(&stripped) {
            let clean = part.trim().trim_start_matches('@').trim();
            let len = clean.chars().count();
            if len < 2 || len > 40 || clean.contains("://") {
                continue;
            }
            let key = clean.to_lowercase();
            if seen.insert(key) {
                out.push(clean.to_string());
            }
        }
    };

    for caps in CREATOR_RX.captures_iter(block) {
        push_author(&caps[1], &mut out);
    }
    for caps in AUTHOR_RX.captures_iter(block) {
        let inner = &caps[1];
        if let Some(name_cap) = NAME_RX.captures(inner) {
            push_author(&name_cap[1], &mut out);
        } else {
            push_author(inner, &mut out);
        }
    }
    for actor in crate::scraper::detail::extract_actors_from_text(title) {
        push_author(&actor, &mut out);
    }
    if out.is_empty() && !description.is_empty() {
        let plain_desc = decode_xml_entities(&TAG_STRIP_RX.replace_all(description, " "));
        for actor in crate::scraper::detail::extract_actors_from_text(&plain_desc) {
            push_author(&actor, &mut out);
        }
    }

    out.truncate(10);
    out
}

fn matches_item_pattern(url: &str, item_pattern: &str) -> bool {
    let p = item_pattern.trim().to_lowercase();
    p.is_empty() || url.to_lowercase().contains(&p)
}

fn is_media_enclosure(url: &str, mime_type: &str) -> bool {
    let lower = mime_type.to_ascii_lowercase();
    if lower.starts_with("image/") {
        return false;
    }
    if lower.contains("mpegurl")
        || lower.starts_with("video/")
        || lower.starts_with("audio/")
        || lower == "application/octet-stream"
    {
        return true;
    }
    MEDIA_EXT_RX.is_match(url)
}

fn is_likely_cover_image_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let without_query_frag = lower
        .split('#')
        .next()
        .unwrap_or(&lower)
        .split('?')
        .next()
        .unwrap_or(&lower);
    if without_query_frag.ends_with(".svg") || without_query_frag.ends_with(".ico") {
        return false;
    }
    for bad in [
        "gravatar",
        "/emoji/",
        "1x1",
        "spacer",
        "blank.gif",
        "pixel.gif",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    true
}

fn is_image_url_or_mime(url: &str, mime_type: &str) -> bool {
    static IMG_EXT_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\.(?:jpe?g|png|webp|gif|avif)(?:\?|$|#)").unwrap());
    let lower_mime = mime_type
        .to_ascii_lowercase()
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if lower_mime.starts_with("image/") {
        return lower_mime != "image/svg+xml" && lower_mime != "image/x-icon";
    }
    IMG_EXT_RX.is_match(url)
}

fn extract_img_url_from_html(html: &str, base_url: &str) -> String {
    static IMG_TAG_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<img\b([^>]*)>").unwrap());
    if html.is_empty() {
        return String::new();
    }
    for caps in IMG_TAG_RX.captures_iter(html) {
        let attrs = &caps[1];
        for attr_name in [
            "data-original",
            "data-src",
            "data-lazy-src",
            "data-lazyload",
            "src",
        ] {
            let raw = parse_attr(attrs, attr_name);
            let raw_trim = raw.trim();
            if raw_trim.is_empty() {
                continue;
            }
            let raw_lower = raw_trim.to_ascii_lowercase();
            if raw_lower.starts_with("data:") || raw_lower.starts_with("javascript:") {
                continue;
            }
            let resolved = resolve_http_url(raw_trim, base_url);
            if is_likely_cover_image_url(&resolved) {
                return resolved;
            }
        }
    }
    String::new()
}

pub fn extract_cover_from_rss_block(block: &str, description: &str, base_url: &str) -> String {
    static MEDIA_THUMB_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<media:thumbnail\b([^>]*)").unwrap());
    static MEDIA_CONTENT_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<media:content\b([^>]*)").unwrap());
    static ENCLOSURE_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<enclosure\b([^>]*)").unwrap());
    static LINK_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<link\b([^>]*)").unwrap());
    static ITUNES_IMAGE_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<itunes:image\b([^>]*)").unwrap());
    static IMAGE_BLOCK_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<image\b[^>]*>([\s\S]*?)</image>").unwrap());

    // 1. <media:thumbnail>
    for caps in MEDIA_THUMB_RX.captures_iter(block) {
        let raw = {
            let u = parse_attr(&caps[1], "url");
            if u.is_empty() {
                parse_attr(&caps[1], "href")
            } else {
                u
            }
        };
        let resolved = resolve_http_url(&raw, base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 2. <media:content> (image)
    for caps in MEDIA_CONTENT_RX.captures_iter(block) {
        let medium = parse_attr(&caps[1], "medium");
        let mime = parse_attr(&caps[1], "type");
        let raw = parse_attr(&caps[1], "url");
        let resolved = resolve_http_url(&raw, base_url);
        if (medium.eq_ignore_ascii_case("image") || is_image_url_or_mime(&resolved, &mime))
            && is_likely_cover_image_url(&resolved)
        {
            return resolved;
        }
    }

    // 3. <enclosure> (image)
    for caps in ENCLOSURE_RX.captures_iter(block) {
        let mime = parse_attr(&caps[1], "type");
        let raw = parse_attr(&caps[1], "url");
        let resolved = resolve_http_url(&raw, base_url);
        if is_image_url_or_mime(&resolved, &mime) && is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 4. Atom <link rel="enclosure"> (image)
    for caps in LINK_RX.captures_iter(block) {
        if !parse_attr(&caps[1], "rel").eq_ignore_ascii_case("enclosure") {
            continue;
        }
        let mime = parse_attr(&caps[1], "type");
        let raw = parse_attr(&caps[1], "href");
        let resolved = resolve_http_url(&raw, base_url);
        if is_image_url_or_mime(&resolved, &mime) && is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 5. <itunes:image>
    for caps in ITUNES_IMAGE_RX.captures_iter(block) {
        let raw = {
            let h = parse_attr(&caps[1], "href");
            if h.is_empty() {
                parse_attr(&caps[1], "url")
            } else {
                h
            }
        };
        let resolved = resolve_http_url(&raw, base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 6. <image><url>...</url></image>
    if let Some(caps) = IMAGE_BLOCK_RX.captures(block) {
        let raw = extract_xml_tag(&caps[1], "url");
        let resolved = resolve_http_url(&raw, base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 7. <img> inside <content:encoded>, <content>, or description
    for html in [
        extract_xml_tag(block, "content:encoded"),
        extract_xml_tag(block, "content"),
        description.to_string(),
    ] {
        let found = extract_img_url_from_html(&html, base_url);
        if !found.is_empty() {
            return found;
        }
    }

    String::new()
}

fn extract_cover_from_html_anchor(attrs: &str, inner: &str, base_url: &str) -> String {
    let from_inner = extract_img_url_from_html(inner, base_url);
    if !from_inner.is_empty() {
        return from_inner;
    }
    for attr_name in [
        "data-cover",
        "data-poster",
        "data-thumb",
        "data-thumbnail",
        "data-bg",
        "data-original",
        "data-src",
    ] {
        let raw = parse_attr(attrs, attr_name);
        let raw_trim = raw.trim();
        if raw_trim.is_empty() {
            continue;
        }
        let resolved = resolve_http_url(raw_trim, base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }
    String::new()
}

pub fn detect_image_mime(buf: &[u8], content_type: &str) -> &'static str {
    if buf.len() >= 3 && buf[0] == 0xff && buf[1] == 0xd8 && buf[2] == 0xff {
        return "image/jpeg";
    }
    if buf.len() >= 4 && &buf[0..4] == b"\x89PNG" {
        return "image/png";
    }
    if buf.len() >= 12 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"WEBP" {
        return "image/webp";
    }
    if buf.len() >= 6 && (&buf[0..6] == b"GIF87a" || &buf[0..6] == b"GIF89a") {
        return "image/gif";
    }
    if buf.len() >= 12 && &buf[4..8] == b"ftyp" {
        return "image/avif";
    }
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ct.starts_with("image/png") {
        "image/png"
    } else if ct.starts_with("image/webp") {
        "image/webp"
    } else if ct.starts_with("image/gif") {
        "image/gif"
    } else if ct.starts_with("image/avif") {
        "image/avif"
    } else {
        "image/jpeg"
    }
}

fn collect_json_ld_cover_urls(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => {
            if !s.trim().is_empty() {
                out.push(s.trim().to_string());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_ld_cover_urls(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["url", "contentUrl"] {
                if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                    if !s.trim().is_empty() {
                        out.push(s.trim().to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

fn extract_cover_from_detail_html(html: &str, base_url: &str) -> String {
    static LD_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)<script\b[^>]*type=["']application/ld\+json["'][^>]*>([\s\S]*?)</script>"#,
        )
        .unwrap()
    });
    static VIDEO_POSTER_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<video\b[^>]*\bposter\s*=\s*["']([^"']+)["']"#).unwrap()
    });
    static UPLOAD_OR_COVER_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)/wp-content/uploads/|/cover\.[a-z0-9]+(?:\?|$)").unwrap()
    });

    // 1. JSON-LD thumbnailUrl / image (root or @graph)
    let mut ld_candidates = Vec::new();
    for caps in LD_RX.captures_iter(html) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&caps[1]) {
            for key in ["thumbnailUrl", "image"] {
                if let Some(field) = val.get(key) {
                    collect_json_ld_cover_urls(field, &mut ld_candidates);
                }
            }
            if let Some(graph) = val.get("@graph").and_then(|v| v.as_array()) {
                for node in graph {
                    for key in ["thumbnailUrl", "image"] {
                        if let Some(field) = node.get(key) {
                            collect_json_ld_cover_urls(field, &mut ld_candidates);
                        }
                    }
                }
            }
        }
    }
    for raw in ld_candidates {
        let resolved = resolve_http_url(&raw, base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 2. og:image / twitter:image / twitter:image:src
    for meta_name in ["og:image", "twitter:image", "twitter:image:src"] {
        let raw = crate::scraper::detail::extract_meta_content(html, meta_name);
        let resolved = resolve_http_url(&raw, base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 3. <video poster="...">
    if let Some(caps) = VIDEO_POSTER_RX.captures(html) {
        let resolved = resolve_http_url(&caps[1], base_url);
        if is_likely_cover_image_url(&resolved) {
            return resolved;
        }
    }

    // 4. HTML content images (prefer non-thumbnail uploads/cover)
    let html_images = crate::scraper::detail::extract_html_image_urls(html, base_url);
    for img in &html_images {
        if !crate::scraper::detail::is_thumbnail_image_url(img)
            && UPLOAD_OR_COVER_RX.is_match(img)
            && is_likely_cover_image_url(img)
        {
            return img.clone();
        }
    }
    for img in html_images {
        if is_likely_cover_image_url(&img) {
            return img;
        }
    }

    String::new()
}

pub async fn resolve_item_cover_url(
    page_url: &str,
    referer: &str,
    cookies: &str,
    credential_origin: Option<&url::Origin>,
    user_agent: &str,
    cancel: &CancellationToken,
) -> CoreResult<String> {
    let parsed = Url::parse(page_url.trim())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CoreError::msg("详情页地址仅支持 http:// 或 https://"));
    }
    let eff_ref = if referer.trim().is_empty() {
        format!("{}/", parsed.origin().ascii_serialization())
    } else {
        referer.trim().to_string()
    };
    let (resolved_url, html) = fetch_text_safe(
        parsed.as_str(),
        credential_origin,
        cookies,
        &eff_ref,
        user_agent,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        2 * 1024 * 1024,
        cancel,
    )
    .await?;
    Ok(extract_cover_from_detail_html(&html, &resolved_url))
}

pub async fn fetch_cover_image_bytes(
    image_url: &str,
    referer: &str,
    cookies: &str,
    credential_origin: Option<&url::Origin>,
    user_agent: &str,
    cancel: &CancellationToken,
) -> CoreResult<(Vec<u8>, &'static str)> {
    let mut current = Url::parse(image_url.trim())?;
    if !matches!(current.scheme(), "http" | "https") {
        return Err(CoreError::msg("封面地址仅支持 http:// 或 https://"));
    }

    let client = global_http_client();
    let timeout_fut = tokio::time::sleep(Duration::from_secs(COVER_FETCH_TIMEOUT_SECS));
    tokio::pin!(timeout_fut);

    let ua = if user_agent.trim().is_empty() {
        RSS_DEFAULT_UA
    } else {
        user_agent.trim()
    };

    for hop in 0..=MAX_REDIRECTS {
        let mut req = client
            .get(current.as_str())
            .header("user-agent", ua)
            .header("accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8");
        if !referer.trim().is_empty() {
            req = req.header("referer", referer.trim());
        }
        if !cookies.trim().is_empty() {
            if let Some(orig) = credential_origin {
                if &current.origin() == orig {
                    req = req.header("cookie", cookies.trim());
                }
            }
        }

        let mut resp = tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::aborted()),
            _ = &mut timeout_fut => return Err(CoreError::msg("封面请求超时")),
            r = req.send() => r?,
        };

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if loc.is_none() || hop == MAX_REDIRECTS {
                return Err(CoreError::msg(format!("封面重定向失败：HTTP {status}")));
            }
            let next = current
                .join(&loc.unwrap())
                .map_err(|_| CoreError::msg("封面重定向目标协议无效"))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(CoreError::msg("封面重定向目标协议无效"));
            }
            current = next;
            continue;
        }

        if !(200..300).contains(&status) {
            let reason = resp.status().canonical_reason().unwrap_or("");
            return Err(CoreError::msg(format!("封面请求失败：HTTP {status} {reason}")));
        }

        if let Some(cl) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        {
            if cl > MAX_COVER_BYTES {
                return Err(CoreError::msg("封面图片体积过大"));
            }
        }

        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let mut buf = Vec::new();
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::aborted()),
                _ = &mut timeout_fut => return Err(CoreError::msg("封面请求超时")),
                c = resp.chunk() => c?,
            };
            let Some(bytes) = chunk else {
                break;
            };
            if buf.len() + bytes.len() > MAX_COVER_BYTES {
                return Err(CoreError::msg("封面图片体积超出上限"));
            }
            buf.extend_from_slice(&bytes);
        }

        if !crate::scraper::artwork::is_valid_image_response(&ct, &buf) {
            return Err(CoreError::msg("封面响应不是有效图片"));
        }
        let mime = detect_image_mime(&buf, &ct);
        return Ok((buf, mime));
    }

    Err(CoreError::msg("封面重定向次数过多"))
}

pub fn make_safe_feed_slug(title: &str, fallback_id: &str) -> String {
    static WS_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    static EXT_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\.(?:m3u8?|mp4|mkv|mov|ts|webm|flv|avi)$").unwrap());
    let mut cleaned = String::with_capacity(title.len());
    for ch in title.chars() {
        if (ch as u32) < 0x20 || "<>:\"/\\|?*#%".contains(ch) {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let collapsed = WS_RX.replace_all(&cleaned, " ").trim().to_string();
    let sliced: String = collapsed.chars().take(80).collect();
    let stripped = EXT_RX.replace(&sliced, "");
    let final_slug = stripped.trim_end_matches(['.', ' ']).to_string();
    if !final_slug.is_empty() {
        return final_slug;
    }
    let id_input = if fallback_id.is_empty() {
        "item"
    } else {
        fallback_id
    };
    let hash = sha256_hex(id_input);
    format!("video-{}", &hash[..12])
}

pub fn parse_rss_or_atom_feed(xml: &str, feed_url: &str, item_pattern: &str) -> ParsedFeedResult {
    static ITEM_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<item\b").unwrap());
    static ENTRY_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<entry\b").unwrap());
    static ITEM_BLOCK_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<item\b[^>]*>([\s\S]*?)</item>").unwrap());
    static ENTRY_BLOCK_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<entry\b[^>]*>([\s\S]*?)</entry>").unwrap());
    static LINK_TAG_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<link\b([^>]*)").unwrap());
    static ENC_TAG_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<(?:enclosure|media:content)\b([^>]*)").unwrap());

    let first_item = ITEM_RX.find(xml).map(|m| m.start());
    let is_atom = first_item.is_none() && ENTRY_RX.is_match(xml);
    let first_idx = if is_atom {
        ENTRY_RX.find(xml).map(|m| m.start())
    } else {
        first_item
    };
    let header = match first_idx {
        Some(idx) => &xml[..idx],
        None => xml,
    };

    let host_fallback = Url::parse(feed_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "RSS 订阅".to_string());
    let feed_title = {
        let t = extract_xml_tag(header, "title");
        if t.is_empty() { host_fallback } else { t }
    };

    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let block_rx = if is_atom {
        &*ENTRY_BLOCK_RX
    } else {
        &*ITEM_BLOCK_RX
    };

    for caps in block_rx.captures_iter(xml) {
        let block = &caps[1];
        let title = extract_xml_tag(block, "title");

        let mut link = String::new();
        if is_atom {
            for l_caps in LINK_TAG_RX.captures_iter(block) {
                let rel = parse_attr(&l_caps[1], "rel").to_ascii_lowercase();
                let href = resolve_http_url(&parse_attr(&l_caps[1], "href"), feed_url);
                if href.is_empty() {
                    continue;
                }
                if rel.is_empty() || rel == "alternate" {
                    link = href;
                    break;
                }
            }
        } else {
            link = resolve_http_url(&extract_xml_tag(block, "link"), feed_url);
        }

        let mut enclosure_url = String::new();
        let mut enclosure_length = 0u64;
        if is_atom {
            for l_caps in LINK_TAG_RX.captures_iter(block) {
                if !parse_attr(&l_caps[1], "rel").eq_ignore_ascii_case("enclosure") {
                    continue;
                }
                let raw_u = parse_attr(&l_caps[1], "href");
                let mime = parse_attr(&l_caps[1], "type");
                let resolved = resolve_http_url(&raw_u, feed_url);
                if resolved.is_empty() || !is_media_enclosure(&resolved, &mime) {
                    continue;
                }
                enclosure_url = resolved;
                let len_s = parse_attr(&l_caps[1], "length");
                if let Ok(len) = len_s.parse::<u64>() {
                    enclosure_length = len;
                }
                break;
            }
        } else {
            for e_caps in ENC_TAG_RX.captures_iter(block) {
                let raw_u = parse_attr(&e_caps[1], "url");
                let mime = parse_attr(&e_caps[1], "type");
                let resolved = resolve_http_url(&raw_u, feed_url);
                if resolved.is_empty() || !is_media_enclosure(&resolved, &mime) {
                    continue;
                }
                enclosure_url = resolved;
                let len_s = {
                    let l = parse_attr(&e_caps[1], "length");
                    if l.is_empty() {
                        parse_attr(&e_caps[1], "fileSize")
                    } else {
                        l
                    }
                };
                if let Ok(len) = len_s.parse::<u64>() {
                    enclosure_length = len;
                }
                break;
            }
        }

        let page_url = if !link.is_empty() {
            link.clone()
        } else {
            enclosure_url.clone()
        };
        let raw_guid = extract_xml_tag(block, if is_atom { "id" } else { "guid" });
        let guid = if !raw_guid.is_empty() {
            raw_guid
        } else if !link.is_empty() {
            link.clone()
        } else if !enclosure_url.is_empty() {
            enclosure_url.clone()
        } else {
            title.clone()
        };
        let pub_date_text = {
            let p = extract_xml_tag(block, if is_atom { "published" } else { "pubDate" });
            if p.is_empty() && is_atom {
                extract_xml_tag(block, "updated")
            } else {
                p
            }
        };
        let description = {
            let d = extract_xml_tag(block, if is_atom { "summary" } else { "description" });
            if d.is_empty() && is_atom {
                extract_xml_tag(block, "content")
            } else {
                d
            }
        };

        if guid.is_empty() || page_url.is_empty() || !matches_item_pattern(&page_url, item_pattern)
        {
            continue;
        }
        if !seen.insert(guid.clone()) {
            continue;
        }

        let final_title = if title.is_empty() {
            guid.clone()
        } else {
            title
        };
        let authors = extract_authors_from_block(block, &final_title, &description);
        let cover_url = extract_cover_from_rss_block(block, &description, feed_url);
        items.push(ParsedFeedItem {
            guid,
            title: final_title,
            link: page_url,
            enclosure_url,
            enclosure_length,
            pub_date: parse_pub_date(&pub_date_text),
            pub_date_text,
            tags: extract_tags_from_block(block, &description),
            authors,
            cover_url,
        });

        if items.len() >= MAX_ITEMS_PER_SOURCE {
            break;
        }
    }

    ParsedFeedResult {
        feed_title,
        items,
        resolved_url: feed_url.to_string(),
    }
}

pub fn parse_html_feed(
    html: &str,
    list_url: &str,
    item_pattern: &str,
    feed_name: &str,
) -> CoreResult<ParsedFeedResult> {
    static TAG_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static WS_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    static A_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<a\b([^>]*)>([\s\S]*?)</a>").unwrap());

    let mut list_parsed = Url::parse(list_url)?;
    list_parsed.set_fragment(None);
    let page_title = WS_RX
        .replace_all(
            &TAG_RX.replace_all(&extract_xml_tag(html, "title"), ""),
            " ",
        )
        .trim()
        .to_string();
    let feed_title = if !feed_name.is_empty() {
        feed_name.to_string()
    } else if !page_title.is_empty() {
        page_title
    } else {
        list_parsed.host_str().unwrap_or("RSS 订阅").to_string()
    };

    let mut items = Vec::new();
    let mut seen_urls = HashSet::new();
    let pattern = item_pattern.trim();

    for caps in A_RX.captures_iter(html) {
        let attrs = &caps[1];
        let inner = &caps[2];
        let raw_href = parse_attr(attrs, "href");
        let raw_lower = raw_href.to_ascii_lowercase();
        if raw_href.is_empty()
            || raw_href.starts_with('#')
            || raw_lower.starts_with("javascript:")
            || raw_lower.starts_with("mailto:")
            || raw_lower.starts_with("tel:")
            || raw_lower.starts_with("data:")
        {
            continue;
        }
        let resolved_str = resolve_http_url(&raw_href, list_url);
        if resolved_str.is_empty() {
            continue;
        }
        let Ok(mut resolved) = Url::parse(&resolved_str) else {
            continue;
        };
        resolved.set_fragment(None);
        if resolved.as_str() == list_parsed.as_str() || STATIC_ASSET_RX.is_match(resolved.path()) {
            continue;
        }
        if !pattern.is_empty() {
            if !matches_item_pattern(resolved.as_str(), pattern) {
                continue;
            }
        } else if resolved.origin() != list_parsed.origin() || resolved.path().len() <= 1 {
            continue;
        }

        let href = resolved.to_string();
        if !seen_urls.insert(href.clone()) {
            continue;
        }

        let inner_text = WS_RX
            .replace_all(&decode_xml_entities(&TAG_STRIP_STR(&TAG_RX, inner)), " ")
            .trim()
            .to_string();
        let attr_title = {
            let t = parse_attr(attrs, "title");
            if !t.is_empty() {
                t
            } else {
                let al = parse_attr(attrs, "aria-label");
                if !al.is_empty() {
                    al
                } else {
                    parse_attr(inner, "alt")
                }
            }
        };
        let path_tail = resolved
            .path()
            .split('/')
            .filter(|s| !s.is_empty())
            .next_back()
            .map(str::to_string)
            .unwrap_or_else(|| resolved.host_str().unwrap_or("").to_string());

        let raw_title = if !inner_text.is_empty() {
            inner_text
        } else if !attr_title.is_empty() {
            attr_title
        } else {
            path_tail
        };
        let title: String = raw_title.chars().take(160).collect();
        let direct_media = if MEDIA_EXT_RX.is_match(&href) {
            href.clone()
        } else {
            String::new()
        };

        let final_title = if title.is_empty() {
            href.clone()
        } else {
            title
        };
        let authors = crate::scraper::detail::extract_actors_from_text(&final_title);
        let cover_url = extract_cover_from_html_anchor(attrs, inner, list_url);
        items.push(ParsedFeedItem {
            guid: href.clone(),
            title: final_title,
            link: href,
            enclosure_url: direct_media,
            enclosure_length: 0,
            pub_date: 0,
            pub_date_text: String::new(),
            tags: Vec::new(),
            authors,
            cover_url,
        });

        if items.len() >= MAX_ITEMS_PER_SOURCE {
            break;
        }
    }

    Ok(ParsedFeedResult {
        feed_title,
        items,
        resolved_url: list_url.to_string(),
    })
}

#[allow(non_snake_case)]
fn TAG_STRIP_STR<'a>(rx: &Regex, input: &'a str) -> String {
    rx.replace_all(input, " ").into_owned()
}

async fn fetch_text_safe(
    target_url: &str,
    credential_origin: Option<&url::Origin>,
    cookies: &str,
    referer: &str,
    user_agent: &str,
    accept: &str,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> CoreResult<(String, String)> {
    let mut current = Url::parse(target_url)?;
    if !matches!(current.scheme(), "http" | "https") {
        return Err(CoreError::msg("地址仅支持 http:// 或 https://"));
    }

    let client = global_http_client();
    let timeout_fut = tokio::time::sleep(Duration::from_secs(FETCH_TIMEOUT_SECS));
    tokio::pin!(timeout_fut);

    let ua = if user_agent.trim().is_empty() {
        RSS_DEFAULT_UA
    } else {
        user_agent.trim()
    };

    for hop in 0..=MAX_REDIRECTS {
        let mut resp_opt = None;
        let mut last_send_err = None;
        for attempt in 0..=2u32 {
            let mut req = client
                .get(current.as_str())
                .header("user-agent", ua)
                .header("accept", accept);
            if !referer.trim().is_empty() {
                req = req.header("referer", referer.trim());
            }
            if !cookies.trim().is_empty() {
                if let Some(orig) = credential_origin {
                    if &current.origin() == orig {
                        req = req.header("cookie", cookies.trim());
                    }
                }
            }
            match tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::aborted()),
                _ = &mut timeout_fut => return Err(CoreError::msg("请求超时")),
                r = req.send() => r,
            } {
                Ok(r) => {
                    resp_opt = Some(r);
                    break;
                }
                Err(e) => {
                    last_send_err = Some(e);
                    if attempt >= 2 {
                        break;
                    }
                    let delay_ms = if attempt == 0 { 500 } else { 1500 };
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(CoreError::aborted()),
                        _ = &mut timeout_fut => return Err(CoreError::msg("请求超时")),
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
            }
        }
        let mut resp = match resp_opt {
            Some(r) => r,
            None => return Err(last_send_err.unwrap().into()),
        };

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if loc.is_none() || hop == MAX_REDIRECTS {
                return Err(CoreError::msg(format!("请求重定向失败：HTTP {status}")));
            }
            let next = current
                .join(&loc.unwrap())
                .map_err(|_| CoreError::msg("重定向目标协议无效"))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(CoreError::msg("重定向目标协议无效"));
            }
            current = next;
            continue;
        }

        if !(200..300).contains(&status) {
            let reason = resp.status().canonical_reason().unwrap_or("");
            return Err(CoreError::msg(format!("HTTP {status} {reason}")));
        }

        if let Some(cl) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        {
            if cl > max_bytes {
                return Err(CoreError::msg(format!(
                    "订阅响应体积过大 ({cl} 字节，上限 {max_bytes} 字节)"
                )));
            }
        }

        let mut buf = Vec::new();
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::aborted()),
                _ = &mut timeout_fut => return Err(CoreError::msg("请求超时")),
                c = resp.chunk() => c?,
            };
            let Some(bytes) = chunk else {
                break;
            };
            if buf.len() + bytes.len() > max_bytes {
                return Err(CoreError::msg(format!(
                    "订阅响应体积超出上限 ({max_bytes} 字节)"
                )));
            }
            buf.extend_from_slice(&bytes);
        }
        return Ok((
            current.to_string(),
            String::from_utf8_lossy(&buf).into_owned(),
        ));
    }
    Err(CoreError::msg("请求重定向次数过多"))
}

const AUTHOR_INDEX_TTL_MS: i64 = 15 * 60_000;
const AUTHOR_INDEX_MAX_BYTES: usize = 16 * 1024 * 1024;
static AUTHOR_INDEX_CACHE: OnceLock<AsyncMutex<HashMap<String, (i64, HashMap<String, String>)>>> =
    OnceLock::new();

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 解析站点同源 `/search-index.json` 中的视频 ID -> 作者映射。
pub fn parse_search_index_author_map(json_text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(serde_json::Value::Array(entries)) =
        serde_json::from_str::<serde_json::Value>(json_text)
    else {
        return map;
    };
    for entry in entries {
        let pair = match entry {
            serde_json::Value::Array(ref arr) if arr.len() >= 3 => {
                let id_opt = arr[0]
                    .as_str()
                    .map(|s| s.trim().to_string())
                    .or_else(|| arr[0].as_u64().map(|n| n.to_string()))
                    .or_else(|| arr[0].as_i64().map(|n| n.to_string()));
                let author_opt = arr[2].as_str().map(|s| s.trim().to_string());
                match (id_opt, author_opt) {
                    (Some(id), Some(author)) if !id.is_empty() && !author.is_empty() => {
                        Some((id, author))
                    }
                    _ => None,
                }
            }
            serde_json::Value::Object(ref obj) => {
                let id_opt = obj.get("id").and_then(|v| {
                    v.as_str()
                        .map(|s| s.trim().to_string())
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                });
                let author_opt = obj
                    .get("nickname")
                    .or_else(|| obj.get("author"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string());
                match (id_opt, author_opt) {
                    (Some(id), Some(author)) if !id.is_empty() && !author.is_empty() => {
                        Some((id, author))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some((id, author)) = pair {
            map.insert(id.to_ascii_lowercase(), author);
        }
    }
    map
}

pub async fn fetch_origin_author_map(
    base_url: &str,
    referer: &str,
    cookies: &str,
    user_agent: &str,
    cancel: &CancellationToken,
) -> HashMap<String, String> {
    if cancel.is_cancelled() {
        return HashMap::new();
    }
    let Ok(parsed) = Url::parse(base_url.trim()) else {
        return HashMap::new();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return HashMap::new();
    }
    let origin = parsed.origin();
    let origin_str = origin.ascii_serialization();
    let now = now_epoch_ms();
    let cache = AUTHOR_INDEX_CACHE.get_or_init(|| AsyncMutex::new(HashMap::new()));
    {
        let guard = cache.lock().await;
        if let Some((fetched_at, map)) = guard.get(&origin_str) {
            if now.saturating_sub(*fetched_at) < AUTHOR_INDEX_TTL_MS {
                return map.clone();
            }
        }
    }

    let index_url = format!("{origin_str}/search-index.json");
    let eff_ref = if referer.trim().is_empty() {
        format!("{origin_str}/")
    } else {
        referer.trim().to_string()
    };
    let fetch_cancel = CancellationToken::new();
    let timeout_fut = tokio::time::sleep(Duration::from_secs(12));
    let res = tokio::select! {
        _ = cancel.cancelled() => Err(CoreError::aborted()),
        _ = timeout_fut => Err(CoreError::msg("作者索引请求超时")),
        r = fetch_text_safe(
            &index_url,
            Some(&origin),
            cookies,
            &eff_ref,
            user_agent,
            "application/json",
            AUTHOR_INDEX_MAX_BYTES,
            &fetch_cancel,
        ) => r,
    };

    if cancel.is_cancelled() {
        return HashMap::new();
    }

    let map = match res {
        Ok((_, text)) => parse_search_index_author_map(&text),
        Err(_) => HashMap::new(),
    };
    let mut guard = cache.lock().await;
    guard.insert(origin_str, (now_epoch_ms(), map.clone()));
    map
}

pub fn enrich_items_with_author_map(
    items: &mut [ParsedFeedItem],
    author_map: &HashMap<String, String>,
) {
    if author_map.is_empty() {
        return;
    }
    for item in items {
        let mut pid = crate::scraper::detail::extract_path_id(&item.link).to_ascii_lowercase();
        if pid.is_empty() {
            pid = crate::scraper::detail::extract_path_id(&item.guid).to_ascii_lowercase();
        }
        if pid.is_empty() {
            continue;
        }
        if let Some(author) = author_map.get(&pid) {
            if !item.authors.iter().any(|a| a.eq_ignore_ascii_case(author)) {
                item.authors.insert(0, author.clone());
            }
        }
    }
}

pub async fn fetch_and_parse_feed(
    opts: &FetchFeedOptions,
    cancel: &CancellationToken,
) -> CoreResult<ParsedFeedResult> {
    let source_parsed = Url::parse(&opts.url)?;
    if !matches!(source_parsed.scheme(), "http" | "https") {
        return Err(CoreError::msg("订阅地址应以 http:// 或 https:// 开头"));
    }
    let referer = if opts.referer.trim().is_empty() {
        format!("{}/", source_parsed.origin().ascii_serialization())
    } else {
        opts.referer.trim().to_string()
    };
    let accept = if opts.mode == RssSourceMode::Html {
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8"
    } else {
        "application/rss+xml,application/atom+xml,application/xml,text/xml;q=0.9,*/*;q=0.8"
    };
    let origin = source_parsed.origin();
    let (resolved_url, text) = fetch_text_safe(
        source_parsed.as_str(),
        Some(&origin),
        &opts.cookies,
        &referer,
        &opts.user_agent,
        accept,
        MAX_FEED_BYTES,
        cancel,
    )
    .await?;

    let mode = opts.mode;
    let item_pattern = opts.item_pattern.clone();
    let parse_url = resolved_url.clone();
    let mut res = tokio::task::spawn_blocking(move || match mode {
        RssSourceMode::Html => parse_html_feed(&text, &parse_url, &item_pattern, ""),
        RssSourceMode::Rss => Ok(parse_rss_or_atom_feed(&text, &parse_url, &item_pattern)),
    })
    .await
    .map_err(|e| CoreError::msg(format!("订阅解析线程异常: {e}")))??;
    if opts.mode == RssSourceMode::Rss && !res.items.is_empty() {
        let author_map = fetch_origin_author_map(
            &res.resolved_url,
            &referer,
            &opts.cookies,
            &opts.user_agent,
            cancel,
        )
        .await;
        enrich_items_with_author_map(&mut res.items, &author_map);
    }
    Ok(res)
}

pub fn extract_media_from_detail_html(html: &str, page_url: &str) -> String {
    static LD_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)<script\b[^>]*type=["']application/ld\+json["'][^>]*>([\s\S]*?)</script>"#,
        )
        .unwrap()
    });
    static ABS_M3U8_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)https?://[^\s"'<>\\]+?\.m3u8(?:\?[^\s"'<>\\]*)?"#).unwrap()
    });
    static REL_M3U8_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:src|url|file)\s*[:=]\s*['"]([^'"]+?\.m3u8(?:\?[^'"]*)?)['"]"#).unwrap()
    });
    static VIDEO_ATTR_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<(?:video|source)\b[^>]*\bsrc\s*=\s*["']([^"']+)["']"#).unwrap()
    });
    static DIRECT_MEDIA_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)https?://[^\s"'<>\\]+?\.(?:mp4|mkv|mov|webm)(?:\?[^\s"'<>\\]*)?"#)
            .unwrap()
    });

    let unescaped = html.replace("\\/", "/");
    let candidates = [html, unescaped.as_str()];

    for caps in LD_RX.captures_iter(html) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&caps[1]) {
            let mut url_candidates = Vec::new();
            if let Some(cu) = val.get("contentUrl").and_then(|v| v.as_str()) {
                url_candidates.push(cu);
            }
            if let Some(arr) = val.get("@graph").and_then(|v| v.as_array()) {
                for node in arr {
                    if let Some(cu) = node.get("contentUrl").and_then(|v| v.as_str()) {
                        url_candidates.push(cu);
                    }
                }
            }
            for cand in url_candidates {
                let resolved = resolve_http_url(cand, page_url);
                if !resolved.is_empty() && MEDIA_EXT_RX.is_match(&resolved) {
                    return resolved;
                }
            }
        }
    }

    for text in candidates {
        if let Some(m) = ABS_M3U8_RX.find(text) {
            let resolved = resolve_http_url(m.as_str(), page_url);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }

    for text in candidates {
        if let Some(caps) = REL_M3U8_RX.captures(text) {
            let resolved = resolve_http_url(&caps[1], page_url);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }

    if let Some(caps) = VIDEO_ATTR_RX.captures(html) {
        let resolved = resolve_http_url(&caps[1], page_url);
        if !resolved.is_empty() {
            if let Ok(u) = Url::parse(&resolved) {
                if !STATIC_ASSET_RX.is_match(u.path()) {
                    return resolved;
                }
            }
        }
    }

    for text in candidates {
        if let Some(m) = DIRECT_MEDIA_RX.find(text) {
            let resolved = resolve_http_url(m.as_str(), page_url);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }

    String::new()
}

pub async fn resolve_rss_item_media(
    item: &RssFeedItem,
    source: &RssSource,
    cancel: &CancellationToken,
) -> CoreResult<ResolvedRssMedia> {
    let source_parsed = Url::parse(&source.url)?;
    let source_origin = source_parsed.origin();
    let page_origin = Url::parse(&item.link)
        .map(|u| u.origin())
        .unwrap_or_else(|_| source_origin.clone());
    let referer = if source.referer.trim().is_empty() {
        format!("{}/", page_origin.ascii_serialization())
    } else {
        source.referer.trim().to_string()
    };
    let user_agent = source.user_agent.trim().to_string();

    let build_media_headers = |target_url: &str| -> HeaderMap {
        let mut h = BTreeMap::new();
        h.insert("referer".to_string(), referer.clone());
        if !user_agent.is_empty() {
            h.insert("user-agent".to_string(), user_agent.clone());
        }
        if !source.cookies.trim().is_empty() {
            if let Ok(tu) = Url::parse(target_url) {
                if tu.origin() == source_origin {
                    h.insert("cookie".to_string(), source.cookies.trim().to_string());
                }
            }
        }
        h
    };

    if !item.enclosure_url.is_empty() && MEDIA_EXT_RX.is_match(&item.enclosure_url) {
        return Ok(ResolvedRssMedia {
            media_url: item.enclosure_url.clone(),
            page_url: item.link.clone(),
            title: item.title.clone(),
            referer: referer.clone(),
            headers: build_media_headers(&item.enclosure_url),
        });
    }

    let (page_url, page_html) = fetch_text_safe(
        &item.link,
        Some(&source_origin),
        &source.cookies,
        &referer,
        &user_agent,
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        4 * 1024 * 1024,
        cancel,
    )
    .await?;

    let mut media_url = extract_media_from_detail_html(&page_html, &page_url);
    if media_url.is_empty() {
        let mut page_headers = BTreeMap::new();
        page_headers.insert("referer".to_string(), referer.clone());
        if !user_agent.is_empty() {
            page_headers.insert("user-agent".to_string(), user_agent.clone());
        }
        if !source.cookies.trim().is_empty() {
            if let Ok(pu) = Url::parse(&page_url) {
                if pu.origin() == source_origin {
                    page_headers.insert("cookie".to_string(), source.cookies.trim().to_string());
                }
            }
        }
        let extracted = extract_media(
            ExtractMediaOptions {
                url: page_url.clone(),
                urls: None,
                headers: page_headers,
                deep: Some(0),
                max_pages: Some(1),
                max_urls: Some(10),
                client: Some(global_http_client()),
                ..Default::default()
            },
            cancel,
        )
        .await?;
        if let Some(first) = extracted.items.into_iter().next() {
            media_url = first.url;
        }
    }

    if media_url.is_empty() {
        return Err(CoreError::msg("详情页未解析到可下载的视频或 M3U8 地址"));
    }

    Ok(ResolvedRssMedia {
        headers: build_media_headers(&media_url),
        media_url,
        page_url,
        title: item.title.clone(),
        referer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_search_index_author_map_and_enrich() {
        let json = r#"[
            ["6af85004e44c0ad8db0529fd", "母狗女儿饥渴求插", "UU睡不着", ["调教"], "25:06", ""],
            [313556, "【粉丝爆操】面基金主粉丝", "UU睡不着", ["萝莉"], "39:50", ""],
            {"id": "36281", "nickname": "UU睡不着"}
        ]"#;
        let map = parse_search_index_author_map(json);
        assert_eq!(map.len(), 3);
        assert_eq!(
            map.get("6af85004e44c0ad8db0529fd").map(String::as_str),
            Some("UU睡不着")
        );
        assert_eq!(map.get("313556").map(String::as_str), Some("UU睡不着"));
        assert_eq!(map.get("36281").map(String::as_str), Some("UU睡不着"));

        let mut items = vec![
            ParsedFeedItem {
                guid: "https://example.com/v/6af85004e44c0ad8db0529fd/".to_string(),
                title: "母狗女儿饥渴求插".to_string(),
                link: "https://example.com/v/6af85004e44c0ad8db0529fd/".to_string(),
                enclosure_url: String::new(),
                enclosure_length: 0,
                pub_date: 0,
                pub_date_text: String::new(),
                tags: vec![],
                authors: vec![],
                cover_url: String::new(),
            },
            ParsedFeedItem {
                guid: "https://example.com/v/313556/".to_string(),
                title: "【粉丝爆操】面基金主粉丝".to_string(),
                link: "https://example.com/v/313556/".to_string(),
                enclosure_url: String::new(),
                enclosure_length: 0,
                pub_date: 0,
                pub_date_text: String::new(),
                tags: vec![],
                authors: vec!["UU睡不着".to_string()],
                cover_url: String::new(),
            },
        ];
        enrich_items_with_author_map(&mut items, &map);
        assert_eq!(items[0].authors, vec!["UU睡不着".to_string()]);
        assert_eq!(items[1].authors, vec!["UU睡不着".to_string()]);
    }

    #[test]
    fn extracts_covers_from_rss_html_and_detects_mime() {
        let xml = r#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
            <channel>
                <title>Test Feed</title>
                <item>
                    <title>Media Thumb</title>
                    <link>https://example.com/v/1</link>
                    <media:thumbnail url="/thumbs/1.jpg" />
                </item>
                <item>
                    <title>Image Enclosure</title>
                    <link>https://example.com/v/2</link>
                    <enclosure url="https://cdn.example.com/2.webp" type="image/webp" length="1234" />
                </item>
                <item>
                    <title>Desc Img</title>
                    <link>https://example.com/v/3</link>
                    <description><![CDATA[<p><img src="https://cdn.example.com/3.png" /></p>]]></description>
                </item>
            </channel>
        </rss>"#;
        let parsed = parse_rss_or_atom_feed(xml, "https://example.com/rss.xml", "");
        assert_eq!(parsed.items.len(), 3);
        assert_eq!(parsed.items[0].cover_url, "https://example.com/thumbs/1.jpg");
        assert_eq!(parsed.items[1].cover_url, "https://cdn.example.com/2.webp");
        assert_eq!(parsed.items[1].enclosure_url, "");
        assert_eq!(parsed.items[2].cover_url, "https://cdn.example.com/3.png");

        let html = r#"<html><body><a href="/watch/42"><img data-src="/img/42.jpg" alt="Clip 42" /></a></body></html>"#;
        let html_parsed = parse_html_feed(html, "https://example.com/list", "", "").unwrap();
        assert_eq!(html_parsed.items.len(), 1);
        assert_eq!(html_parsed.items[0].cover_url, "https://example.com/img/42.jpg");

        assert_eq!(detect_image_mime(&[0xff, 0xd8, 0xff, 0xe0], ""), "image/jpeg");
        assert_eq!(detect_image_mime(b"\x89PNG\r\n\x1a\n", ""), "image/png");
        assert_eq!(detect_image_mime(b"RIFF\x00\x00\x00\x00WEBP", ""), "image/webp");
        assert_eq!(detect_image_mime(b"GIF89a", ""), "image/gif");
        assert_eq!(detect_image_mime(b"", "image/avif"), "image/avif");
    }

    #[test]
    fn fast_xml_tag_and_attr_scanners_handle_edge_cases() {
        let block = concat!(
            "<item><title2>wrong</title2>",
            "<TITLE lang=\"zh\">",
            "<![CDATA[中文标题 </TITLE> 结束]]>",
            "</TITLE>",
            "<empty />",
            "<empty>ok</empty>",
            "<desc>A &amp; B</desc></item>"
        );
        assert_eq!(extract_xml_tag(block, "title"), "中文标题 </TITLE> 结束");
        assert_eq!(extract_xml_tag(block, "empty"), "ok");
        assert_eq!(extract_xml_tag(block, "desc"), "A & B");
        assert_eq!(extract_xml_tag(block, "missing"), "");

        let attrs = r#"title="url=fake" data-src='/a/b.jpg' url="https://ok.test/1?a=1&amp;b=2" plain=yes"#;
        assert_eq!(parse_attr(attrs, "url"), "https://ok.test/1?a=1&b=2");
        assert_eq!(parse_attr(attrs, "src"), "");
        assert_eq!(parse_attr(attrs, "data-src"), "/a/b.jpg");
        assert_eq!(parse_attr(attrs, "plain"), "yes");
    }
}
