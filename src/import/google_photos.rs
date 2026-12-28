// Photo Frame Manager — DRM/GBM/EGL digital photo frame.
// Copyright (C) 2026 Daniel Mikusa <dan@mikusa.com>
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Google Photos public-album source.
//!
//! Public albums have no unauthenticated API, so this source follows the same
//! requests the public album web page makes: fetch the album HTML, read the
//! embedded `ds:1` data, and page past the first 300 items with the internal
//! `snAcKc` batchexecute endpoint. Downloads use the `=d` variant of each
//! photo's base URL, which returns the original file.
//!
//! The album listing has no delta endpoint, so the cursor is a compact set of
//! hashed photo IDs already seen. A sync still lists every page (so photos
//! inserted anywhere in the album are found), but only downloads items whose
//! IDs are new. The stored set is pruned to IDs currently in the album, which
//! keeps it bounded by album size.

use crate::import::http;
use crate::import::remote::{RemotePhoto, RemotePhotoSource};
use reqwest::blocking::Client;
use reqwest::header::{LOCATION, USER_AGENT};
use reqwest::redirect::Policy;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

const API_BASE: &str = "https://photos.google.com";
const MINIMAL_USER_AGENT: &str = "Mozilla/5.0";
const MAX_PAGES: usize = 1_000;
const CURSOR_PREFIX: &str = "gphotos:";
const VIDEO_METADATA_KEY: &str = "76647426";
const SID_KEY: &str = "FdrFJe";
const BL_PREFIX: &str = "boq_photosuiserver_";

pub struct GooglePhotosSource {
    client: Client,
    album: AlbumRef,
    api_base: String,
    downloaded_filename: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AlbumRef {
    album_id: String,
    key: Option<String>,
    url: String,
}

/// One entry embedded in the album page or returned by batchexecute.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AlbumItem {
    id: String,
    base_url: Option<String>,
    is_video: bool,
}

struct AlbumPage {
    items: Vec<AlbumItem>,
    next_cursor: String,
    sid: Option<String>,
    bl: Option<String>,
}

impl GooglePhotosSource {
    /// Resolve credentials from source params and open the album URL. Tests
    /// pass a mock API root so the whole connect path can be exercised.
    pub(crate) fn connect_to(config: &HashMap<String, String>, api_base: &str) -> io::Result<Self> {
        let share_url = config
            .get("share_url")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("Missing 'share_url' for Google Photos source"))?;
        validate_share_url(share_url).map_err(io::Error::other)?;

        let album = resolve_album_ref(share_url)?;
        let client = http::build_client()?;
        Ok(GooglePhotosSource {
            client,
            album,
            api_base: api_base.to_string(),
            downloaded_filename: None,
        })
    }

    /// Fetch the first page embedded in the public album HTML.
    fn fetch_album_page(&mut self) -> io::Result<AlbumPage> {
        let url = self.album.url.clone();
        let resp = http::send_with_retry(|| {
            self.client
                .get(&url)
                .header(USER_AGENT, MINIMAL_USER_AGENT)
                .send()
                .map_err(io::Error::other)
        })?;

        if !resp.status().is_success() {
            return Err(io::Error::other(format!(
                "Google Photos album request failed: {}",
                resp.status()
            )));
        }

        let html = resp.text().map_err(io::Error::other)?;
        let (items, next_cursor) = parse_album_html(&html)?;
        let sid = extract_json_string(&html, SID_KEY);
        let bl = extract_json_string(&html, "cfb2h")
            .or_else(|| extract_prefixed_token(&html, BL_PREFIX));

        Ok(AlbumPage {
            items,
            next_cursor,
            sid,
            bl,
        })
    }

    /// Fetch one page of additional items using the internal `snAcKc` RPC.
    fn fetch_next_page(
        &self,
        cursor: &str,
        sid: &str,
        bl: &str,
    ) -> io::Result<(Vec<AlbumItem>, String)> {
        let inner = serde_json::to_string(&serde_json::json!([
            self.album.album_id,
            cursor,
            Value::Null,
            self.album.key,
        ]))
        .map_err(io::Error::other)?;
        let f_req = serde_json::json!([[["snAcKc", inner, Value::Null, "generic"]]]).to_string();
        let body = format!("f.req={}", urlencoding(&f_req));

        let url = format!(
            "{}/_/PhotosUi/data/batchexecute?rpcids=snAcKc&source-path={}&bl={}&f.sid={}&hl=en&soc-st=1&soc-uf=1&soc-at=1&soc-f=1&_reqid=100001&rt=c",
            self.api_base,
            urlencoding(&format!("/share/{}", self.album.album_id)),
            urlencoding(bl),
            urlencoding(sid),
        );
        let client = &self.client;
        let referer = self.album.url.clone();
        let body_for_attempt = body.clone();
        let resp = http::send_with_retry(move || {
            client
                .post(&url)
                .header(USER_AGENT, MINIMAL_USER_AGENT)
                .header(
                    "Content-Type",
                    "application/x-www-form-urlencoded;charset=UTF-8",
                )
                .header("X-Same-Domain", "1")
                .header("Origin", API_BASE)
                .header("Referer", &referer)
                .body(body_for_attempt.clone())
                .send()
                .map_err(io::Error::other)
        })?;

        if !resp.status().is_success() {
            return Err(io::Error::other(format!(
                "Google Photos album pagination failed: {}",
                resp.status()
            )));
        }

        let text = resp.text().map_err(io::Error::other)?;
        parse_batchexecute_response(&text)
    }
}

impl RemotePhotoSource for GooglePhotosSource {
    fn connect(config: &HashMap<String, String>) -> io::Result<Self> {
        Self::connect_to(config, API_BASE)
    }

    fn list_changes(&mut self, cursor: Option<&str>) -> io::Result<(Vec<RemotePhoto>, String)> {
        let previously_seen = parse_seen_cursor(cursor);

        let first = self.fetch_album_page()?;
        let sid = first.sid;
        let bl = first.bl;
        let mut next_cursor = first.next_cursor;

        let mut photos = Vec::new();
        let mut emitted_ids = HashSet::new();
        let mut current_ids = HashSet::new();

        let collect_page = |items: Vec<AlbumItem>,
                            photos: &mut Vec<RemotePhoto>,
                            current_ids: &mut HashSet<String>,
                            emitted_ids: &mut HashSet<String>| {
            for item in items {
                let hash = photo_id_hash(&item.id);
                current_ids.insert(hash.clone());
                if item.is_video || item.base_url.is_none() {
                    continue;
                }
                if !emitted_ids.insert(item.id.clone()) {
                    continue;
                }
                if previously_seen.contains(&hash) {
                    continue;
                }
                photos.push(RemotePhoto {
                    remote_id: item.base_url.expect("checked above"),
                    filename: format!("{}.jpg", item.id),
                    size_bytes: None,
                });
            }
        };

        collect_page(first.items, &mut photos, &mut current_ids, &mut emitted_ids);

        let mut pages = 1usize;
        while !next_cursor.is_empty() {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(io::Error::other(format!(
                    "Google Photos album listing exceeded {MAX_PAGES} pages"
                )));
            }
            let sid_value = sid.clone().ok_or_else(|| {
                io::Error::other("Google Photos album page is missing the batchexecute session id")
            })?;
            let bl_value = bl.clone().ok_or_else(|| {
                io::Error::other("Google Photos album page is missing the batchexecute build label")
            })?;

            let (items, new_cursor) = self.fetch_next_page(&next_cursor, &sid_value, &bl_value)?;
            collect_page(items, &mut photos, &mut current_ids, &mut emitted_ids);
            if new_cursor == next_cursor {
                return Err(io::Error::other(
                    "Google Photos album pagination cursor did not advance",
                ));
            }
            next_cursor = new_cursor;
        }

        // Keep only IDs currently in the album so the cursor cannot grow
        // forever as photos are removed and re-added.
        let mut kept: Vec<String> = current_ids.into_iter().collect();
        kept.sort();
        let new_cursor = format!("{CURSOR_PREFIX}{}", kept.join(","));
        Ok((photos, new_cursor))
    }

    fn download(&mut self, remote_id: &str, dest: &Path) -> io::Result<()> {
        self.downloaded_filename = None;
        let url = format!("{remote_id}=d");
        let resp = http::send_with_retry(|| {
            self.client
                .get(&url)
                .header(USER_AGENT, MINIMAL_USER_AGENT)
                .send()
                .map_err(io::Error::other)
        })?;

        if !resp.status().is_success() {
            return Err(io::Error::other(format!(
                "Google Photos download failed: {}",
                resp.status()
            )));
        }

        self.downloaded_filename = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(filename_from_content_disposition);
        http::download_to_file(resp, dest)
    }

    fn take_download_filename(&mut self) -> Option<String> {
        self.downloaded_filename.take()
    }
}

/// Validate a public Google Photos share link without touching the network.
pub fn validate_share_url(input: &str) -> Result<(), String> {
    let url = input.trim();
    if url.is_empty() {
        return Err("Google Photos share link is required.".into());
    }
    let Some(parts) = split_url(url) else {
        return Err("Google Photos share link must be an http(s) URL.".into());
    };
    if !is_allowed_host(parts.host) {
        return Err(
            "Google Photos share link must use photos.app.goo.gl or photos.google.com.".into(),
        );
    }
    if parse_full_share_url(url).is_some() {
        return Ok(());
    }
    if parts.host.eq_ignore_ascii_case("photos.app.goo.gl") {
        let path = parts.path.trim_matches('/');
        if !path.is_empty() {
            return Ok(());
        }
    }
    #[cfg(test)]
    if is_loopback_host(parts.host) && !parts.path.trim_matches('/').is_empty() {
        return Ok(());
    }
    Err("Google Photos share link is not a recognized album link.".into())
}

fn resolve_album_ref(share_url: &str) -> io::Result<AlbumRef> {
    if let Some(album) = parse_full_share_url(share_url) {
        return Ok(album);
    }

    // Short links redirect to the full album URL. Avoid following the redirect
    // on a browser User-Agent: that is fine for HEAD with a minimal UA, which
    // returns a 302 with the Location header.
    let client = Client::builder()
        .timeout(http::REQUEST_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .map_err(io::Error::other)?;
    let resp = http::send_with_retry(|| {
        client
            .head(share_url)
            .header(USER_AGENT, MINIMAL_USER_AGENT)
            .send()
            .map_err(io::Error::other)
    })?;
    let status = resp.status();
    if status.is_redirection() {
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| io::Error::other("Google Photos short link had no redirect target"))?;
        return parse_full_share_url(location).ok_or_else(|| {
            io::Error::other("Google Photos short link redirected to an unrecognized album URL")
        });
    }
    Err(io::Error::other(format!(
        "Google Photos short link did not redirect (HTTP {status})"
    )))
}

fn parse_full_share_url(url: &str) -> Option<AlbumRef> {
    let parts = split_url(url.trim())?;
    if !is_allowed_host(parts.host) {
        return None;
    }
    let after = parts.path.split_once("/share/")?.1;
    let album_id = after.split('/').next().unwrap_or("").trim();
    if album_id.is_empty() {
        return None;
    }
    let key = form_urlencoded::parse(parts.query.as_bytes())
        .find(|(name, _)| name == "key")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty());
    let mut resolved_url = format!("{}://{}{}", parts.scheme, parts.authority, parts.path);
    if let Some(key) = &key {
        resolved_url.push_str("?key=");
        resolved_url.push_str(&urlencoding(key));
    }
    Some(AlbumRef {
        album_id: album_id.to_string(),
        key,
        url: resolved_url,
    })
}

struct UrlParts<'a> {
    scheme: &'a str,
    authority: &'a str,
    host: &'a str,
    path: &'a str,
    query: &'a str,
}

fn split_url(url: &str) -> Option<UrlParts<'_>> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split_once(']')
            .map(|(host, _)| &host[1..])
            .unwrap_or(host_port)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    Some(UrlParts {
        scheme,
        authority,
        host,
        path,
        query,
    })
}

#[cfg(test)]
fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_allowed_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "photos.app.goo.gl" | "photos.google.com" | "www.photos.google.com"
    ) {
        return true;
    }
    #[cfg(test)]
    if is_loopback_host(&host) {
        return true;
    }
    false
}

/// Extract the `ds:1` album items and next-page cursor from the album HTML.
fn parse_album_html(html: &str) -> io::Result<(Vec<AlbumItem>, String)> {
    let marker = "key: 'ds:1'";
    let marker_index = html
        .find(marker)
        .ok_or_else(|| io::Error::other("Google Photos album page did not contain album data"))?;
    let after_key = &html[marker_index + marker.len()..];
    let data_index = after_key
        .find("data:")
        .ok_or_else(|| io::Error::other("Google Photos album data was missing its payload"))?;
    let json = after_key[data_index + "data:".len()..].trim_start();
    let value = parse_first_json_value(json)?;
    let array = value
        .as_array()
        .ok_or_else(|| io::Error::other("Google Photos album data was not an array"))?;
    let items = parse_items(array.get(1));
    let cursor = array
        .get(2)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((items, cursor))
}

fn parse_batchexecute_response(body: &str) -> io::Result<(Vec<AlbumItem>, String)> {
    let body = body.strip_prefix(")]}'").unwrap_or(body);
    let start = body
        .find('[')
        .ok_or_else(|| io::Error::other("Google Photos pagination response was empty"))?;
    let value = parse_first_json_value(&body[start..])?;
    let outer = value
        .as_array()
        .ok_or_else(|| io::Error::other("Google Photos pagination response was not an array"))?;

    for entry in outer {
        let Some(entry) = entry.as_array() else {
            continue;
        };
        if entry.first().and_then(Value::as_str) != Some("wrb.fr")
            || entry.get(1).and_then(Value::as_str) != Some("snAcKc")
        {
            continue;
        }
        let payload = entry
            .get(2)
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("Google Photos pagination payload was missing"))?;
        let payload: Value = serde_json::from_str(payload).map_err(io::Error::other)?;
        let array = payload
            .as_array()
            .ok_or_else(|| io::Error::other("Google Photos pagination payload was not an array"))?;
        let items = parse_items(array.get(1));
        let cursor = array
            .get(2)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Ok((items, cursor));
    }

    Err(io::Error::other(
        "Google Photos pagination response had no snAcKc result",
    ))
}

fn parse_first_json_value(input: &str) -> io::Result<Value> {
    let mut stream = serde_json::Deserializer::from_str(input).into_iter::<Value>();
    stream
        .next()
        .ok_or_else(|| io::Error::other("Google Photos response was empty"))?
        .map_err(io::Error::other)
}

fn parse_items(value: Option<&Value>) -> Vec<AlbumItem> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items.iter().filter_map(parse_item).collect()
}

fn parse_item(value: &Value) -> Option<AlbumItem> {
    let array = value.as_array()?;
    let id = array.first()?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let metadata = array.get(9).and_then(Value::as_object);
    let is_video = metadata.is_some_and(|meta| meta.contains_key(VIDEO_METADATA_KEY));
    let base_url = array
        .get(1)
        .and_then(Value::as_array)
        .and_then(|media| media.first())
        .and_then(Value::as_str)
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty());
    Some(AlbumItem {
        id: id.to_string(),
        base_url,
        is_video,
    })
}

fn extract_json_string(html: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = html.find(&needle)? + needle.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    let value = &rest[..end];
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn extract_prefixed_token(html: &str, prefix: &str) -> Option<String> {
    let start = html.find(prefix)?;
    let rest = &html[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-'))
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(rest[..end].to_string())
    }
}

fn parse_seen_cursor(cursor: Option<&str>) -> HashSet<String> {
    let Some(rest) = cursor.and_then(|cursor| cursor.strip_prefix(CURSOR_PREFIX)) else {
        return HashSet::new();
    };
    rest.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// Stable 64-bit FNV-1a hash used to keep cursors compact. A collision would
/// only make a new photo look already-seen, which is negligible at 64 bits.
fn photo_id_hash(id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Extract a filename from a `Content-Disposition` header.
fn filename_from_content_disposition(header: &str) -> Option<String> {
    let mut plain = None;
    for part in header.split(';').skip(1) {
        let part = part.trim();
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("filename*") {
            let decoded = value
                .split_once("''")
                .map(|(_, encoded)| percent_decode(encoded))
                .unwrap_or_else(|| value.trim_matches('"').to_string());
            if !decoded.is_empty() {
                return Some(decoded);
            }
        } else if name.eq_ignore_ascii_case("filename") {
            let value = value.trim_matches('"').to_string();
            if !value.is_empty() {
                plain = Some(value);
            }
        }
    }
    plain
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-encode a string for use in a URL query parameter.
fn urlencoding(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                result.push(b as char)
            }
            b' ' => result.push('+'),
            _ => result.push_str(&format!("%{:02X}", b)),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::test_http::{TestReply, TestServer};
    use serde_json::json;

    fn image_item(id: &str, base_url: &str) -> Value {
        json!([
            id,
            [base_url, 1920, 1080],
            1_700_000_000_000u64,
            "opaque",
            -18000000,
            1_700_000_000_000u64,
            [],
            [],
            [],
            {"15": 123, "101428965": [0, "token"]}
        ])
    }

    fn video_item(id: &str, base_url: &str) -> Value {
        json!([
            id,
            [base_url, 1920, 1080],
            1_700_000_000_000u64,
            "opaque",
            -18000000,
            1_700_000_000_000u64,
            [],
            [],
            [],
            {"15": 123, "76647426": [23444, null, 1920, 1080]}
        ])
    }

    fn album_html(items: Value, cursor: &str) -> String {
        let data = json!([null, items, cursor, null, null, null]);
        format!(
            r#"<html><script>window.WIZ_global_data = {{"FdrFJe":"sid-123","cfb2h":"boq_photosuiserver_test"}};</script><script>AF_initDataCallback({{key: 'ds:1', hash: '2', data:{data}, sideChannel:{{}}}});</script></html>"#
        )
    }

    fn batchexecute_body(items: Value, cursor: Value) -> String {
        let payload = json!([null, items, cursor, null, null, null]).to_string();
        let outer = json!([["wrb.fr", "snAcKc", payload, null, null, null, "generic"]]).to_string();
        format!(")]}}'\n\n{}\n{}", outer.len(), outer)
    }

    fn test_source(server: &TestServer) -> GooglePhotosSource {
        let config = HashMap::from([(
            "share_url".to_string(),
            format!("{}/share/ALBUM?key=KEY", server.base_url),
        )]);
        GooglePhotosSource::connect_to(&config, &server.base_url).unwrap()
    }

    #[test]
    fn test_validate_share_url() {
        assert!(validate_share_url("https://photos.app.goo.gl/RRmoy7iwoJUxorei7").is_ok());
        assert!(
            validate_share_url("https://photos.google.com/share/AF1QipN2?key=NHNMS2pn").is_ok()
        );
        assert!(validate_share_url("https://example.com/share/abc").is_err());
        assert!(validate_share_url("photos.app.goo.gl/abc").is_err());
        assert!(validate_share_url("").is_err());
    }

    #[test]
    fn test_parse_full_share_url_extracts_album_and_key() {
        let album =
            parse_full_share_url("https://photos.google.com/share/AF1QipN2?key=NHNMS2pn&hl=en")
                .unwrap();
        assert_eq!(album.album_id, "AF1QipN2");
        assert_eq!(album.key.as_deref(), Some("NHNMS2pn"));
        assert_eq!(
            album.url,
            "https://photos.google.com/share/AF1QipN2?key=NHNMS2pn"
        );
    }

    #[test]
    fn test_connect_resolves_short_link_redirect() {
        let server = TestServer::start(|req, _| {
            if req.method == "HEAD" {
                TestReply::status(302)
                    .with_header("Location", "https://photos.google.com/share/ALBUM?key=KEY")
            } else {
                TestReply::status(404)
            }
        });
        let config = HashMap::from([(
            "share_url".to_string(),
            format!("{}/short", server.base_url),
        )]);
        // Localhost short links are accepted for tests; the redirect target is
        // parsed with the real album URL shape.
        let source = GooglePhotosSource::connect_to(&config, &server.base_url).unwrap();
        assert_eq!(source.album.album_id, "ALBUM");
        assert_eq!(source.album.key.as_deref(), Some("KEY"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "HEAD");
        assert_eq!(requests[0].header("User-Agent"), Some("Mozilla/5.0"));
    }

    #[test]
    fn test_list_changes_parses_album_skips_videos_and_paginates() {
        let server =
            TestServer::start(
                move |req, _| match (req.method.as_str(), req.url.as_str()) {
                    ("GET", "/share/ALBUM?key=KEY") => TestReply::new(
                        200,
                        album_html(
                            json!([
                                image_item("PHOTO1", "http://example.test/pw/ONE"),
                                video_item("VIDEO1", "http://example.test/pw/VIDEO")
                            ]),
                            "CURSOR1",
                        ),
                    ),
                    ("POST", url) if url.starts_with("/_/PhotosUi/data/batchexecute?") => {
                        assert!(url.contains("rpcids=snAcKc"));
                        assert!(url.contains("f.sid=sid-123"));
                        assert!(url.contains("bl=boq_photosuiserver_test"));
                        let body = &req.body;
                        assert!(body.starts_with("f.req="));
                        TestReply::new(
                            200,
                            batchexecute_body(
                                json!([image_item("PHOTO2", "http://example.test/pw/TWO")]),
                                json!(""),
                            ),
                        )
                    }
                    _ => TestReply::status(404),
                },
            );

        let mut source = test_source(&server);
        let (photos, cursor) = source.list_changes(None).unwrap();

        let ids: Vec<&str> = photos.iter().map(|p| p.remote_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["http://example.test/pw/ONE", "http://example.test/pw/TWO"]
        );
        assert_eq!(photos[0].filename, "PHOTO1.jpg");
        assert!(cursor.starts_with(CURSOR_PREFIX));
        assert!(cursor.contains(&photo_id_hash("PHOTO1")));
        assert!(cursor.contains(&photo_id_hash("PHOTO2")));
        assert!(cursor.contains(&photo_id_hash("VIDEO1")));

        // The batchexecute request carries the cursor and album key in f.req.
        let batchexecute = server
            .requests()
            .into_iter()
            .find(|r| r.method == "POST")
            .expect("batchexecute request");
        assert!(batchexecute.header("X-Same-Domain").is_some());
        assert!(batchexecute.header("Origin").is_some());
        assert!(batchexecute.body.contains("CURSOR1"));
        assert!(batchexecute.body.contains("KEY"));
    }

    #[test]
    fn test_list_changes_filters_seen_ids_from_cursor() {
        let server =
            TestServer::start(
                move |req, _| match (req.method.as_str(), req.url.as_str()) {
                    ("GET", "/share/ALBUM?key=KEY") => TestReply::new(
                        200,
                        album_html(
                            json!([
                                image_item("PHOTO1", "http://example.test/pw/ONE"),
                                image_item("PHOTO2", "http://example.test/pw/TWO")
                            ]),
                            "",
                        ),
                    ),
                    _ => TestReply::status(404),
                },
            );

        let mut source = test_source(&server);
        let cursor = format!("{CURSOR_PREFIX}{}", photo_id_hash("PHOTO1"));
        let (photos, new_cursor) = source.list_changes(Some(&cursor)).unwrap();

        let ids: Vec<&str> = photos.iter().map(|p| p.remote_id.as_str()).collect();
        assert_eq!(ids, vec!["http://example.test/pw/TWO"]);
        assert!(new_cursor.contains(&photo_id_hash("PHOTO1")));
        assert!(new_cursor.contains(&photo_id_hash("PHOTO2")));
    }

    #[test]
    fn test_list_changes_empty_album_returns_empty_and_resets_cursor() {
        let server =
            TestServer::start(move |_req, _| TestReply::new(200, album_html(json!([]), "")));
        let mut source = test_source(&server);
        let old_cursor = format!("{CURSOR_PREFIX}{}", photo_id_hash("OLD"));
        let (photos, cursor) = source.list_changes(Some(&old_cursor)).unwrap();
        assert!(photos.is_empty());
        assert_eq!(cursor, CURSOR_PREFIX);
    }

    #[test]
    fn test_list_changes_rejects_missing_static_data() {
        let server = TestServer::start(move |_req, _| TestReply::new(200, "<html>nothing</html>"));
        let mut source = test_source(&server);
        let err = source.list_changes(None).unwrap_err();
        assert!(err.to_string().contains("album data"), "{err}");
    }

    #[test]
    fn test_list_changes_detects_non_advancing_cursor() {
        let server = TestServer::start(move |req, _| match req.method.as_str() {
            "GET" => TestReply::new(
                200,
                album_html(
                    json!([image_item("PHOTO1", "http://example.test/pw/ONE")]),
                    "CURSOR1",
                ),
            ),
            "POST" => TestReply::new(200, batchexecute_body(json!([]), json!("CURSOR1"))),
            _ => TestReply::status(404),
        });
        let mut source = test_source(&server);
        let err = source.list_changes(None).unwrap_err();
        assert!(err.to_string().contains("did not advance"), "{err}");
    }

    #[test]
    fn test_list_changes_rejects_unavailable_album() {
        let server = TestServer::start(move |_req, _| TestReply::status(404));
        let mut source = test_source(&server);
        let err = source.list_changes(None).unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[test]
    fn test_download_uses_d_variant_and_reads_content_disposition() {
        let server = TestServer::start(move |req, _| match req.url.as_str() {
            "/pw/ONE=d" => TestReply::new(200, b"jpeg-bytes".to_vec()).with_header(
                "Content-Disposition",
                r#"attachment;filename="IMG_2423.jpeg""#,
            ),
            _ => TestReply::status(404),
        });
        let mut source = test_source(&server);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("fallback.jpg");

        source
            .download(&format!("{}/pw/ONE", server.base_url), &dest)
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"jpeg-bytes");
        assert_eq!(
            source.take_download_filename().as_deref(),
            Some("IMG_2423.jpeg")
        );
        assert_eq!(source.take_download_filename(), None);
        assert_eq!(server.requests()[0].url, "/pw/ONE=d");
        assert_eq!(
            server.requests()[0].header("User-Agent"),
            Some("Mozilla/5.0")
        );
    }

    #[test]
    fn test_download_reports_http_failure() {
        let server = TestServer::start(move |_req, _| TestReply::status(500));
        let mut source = test_source(&server);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.jpg");
        let err = source
            .download(&format!("{}/pw/ONE", server.base_url), &dest)
            .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
        assert!(!dest.exists());
    }

    #[test]
    fn test_filename_from_content_disposition() {
        assert_eq!(
            filename_from_content_disposition(r#"attachment;filename="IMG_2423.jpeg""#).as_deref(),
            Some("IMG_2423.jpeg")
        );
        assert_eq!(
            filename_from_content_disposition("attachment; filename=photo.heic").as_deref(),
            Some("photo.heic")
        );
        assert_eq!(
            filename_from_content_disposition("attachment; filename*=UTF-8''My%20Photo.jpg")
                .as_deref(),
            Some("My Photo.jpg")
        );
        assert_eq!(filename_from_content_disposition("inline"), None);
    }

    #[test]
    fn test_parse_album_html_tolerates_extra_data_after_payload() {
        let html = album_html(
            json!([image_item("PHOTO1", "http://example.test/pw/ONE")]),
            "CUR",
        );
        assert!(html.contains("sideChannel"));
        let (items, cursor) = parse_album_html(&html).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "PHOTO1");
        assert_eq!(cursor, "CUR");
    }
}
