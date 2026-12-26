use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, Local, NaiveDate, NaiveTime};
use cipher::block_padding::Pkcs7;
use cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha1::Sha1;
use tokio::sync::{Mutex, Notify};
use tokio_util::io::ReaderStream;

// ---------------------------------------------------------------------------
// Fixed iegeek profile constants (ported from the reference Python client)
// ---------------------------------------------------------------------------

const SOURCE_APP: &str = "81";
const APP_VER: &str = "5.5.2";
const APP_VER_CODE: &str = "552";
const PARTNER_ID: &str = "81";
const TTID: &str = "a";
const PHONE_TYPE: &str = "a";
const REDIRECT_URL: &str = "https://apis.cloudedge360.com";
const DEFAULT_CA_KEY: &str = "bc29be30292a4309877807e101afbd51";
const DEFAULT_CA_SECRET: &str = "35a69fd1-6527-4566-b190-921f9a651488";
const DES_KEY: &[u8; 24] = b"123456781234567812345678";
const DES_IV: &[u8; 8] = b"01234567";
const USER_AGENT: &str = "Mozilla/5.0 (Linux; U; Android 14; en-us; Pixel Build/UP1A.231105.001) \
AppleWebKit/533.1 (KHTML, like Gecko) Version/5.0 Mobile Safari/533.1";

const DEVICE_CATEGORIES: &[&str] = &[
    "ipc",
    "snap",
    "doorbell",
    "voiceBell",
    "fourthGeneration",
    "cellular",
    "light",
    "pictureDoorBell",
    "nvr",
    "nvr-neutral",
    "base",
    "chime",
];

// ---------------------------------------------------------------------------
// Credentials / env loading
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Creds {
    email: String,
    password: String,
    country_code: String,
    phone_code: String,
}

impl std::fmt::Debug for Creds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Creds { .. }")
    }
}

fn load_env_map(path: &Path) -> Result<BTreeMap<String, String>> {
    let text = std::fs::read_to_string(path).map_err(|_| anyhow!("cannot read env file"))?;
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().trim_start_matches("export ").trim().to_string();
        let raw = v.trim();
        let val = if raw.len() >= 2
            && ((raw.starts_with('"') && raw.ends_with('"'))
                || (raw.starts_with('\'') && raw.ends_with('\'')))
        {
            &raw[1..raw.len() - 1]
        } else {
            raw
        };
        map.insert(key, val.to_string());
    }
    Ok(map)
}

#[derive(Clone)]
struct VideoConfig {
    rtsp_url: Option<String>,
    rtsp_username: String,
    rtsp_password: Option<String>,
    camera_ip_fallback: Option<String>,
    ffmpeg: String,
}

impl std::fmt::Debug for VideoConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VideoConfig { .. }")
    }
}

impl VideoConfig {
    fn rtsp_configured(&self) -> bool {
        self.rtsp_url.is_some() || self.rtsp_password.is_some()
    }
}

fn parse_creds(map: &BTreeMap<String, String>) -> Result<Creds> {
    if let Some(profile) = map.get("PROFILE") {
        if !profile.trim().eq_ignore_ascii_case("iegeek") {
            return Err(anyhow!("unsupported PROFILE (must be iegeek)"));
        }
    }
    let email = map
        .get("EMAIL")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing EMAIL in env file"))?;
    let password = map
        .get("PASSWORD")
        .cloned()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing PASSWORD in env file"))?;
    let country_code = map
        .get("COUNTRY_CODE")
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "CA".to_string());
    let phone_code = map
        .get("PHONE_CODE")
        .map(|s| s.trim().trim_start_matches('+').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "1".to_string());
    Ok(Creds {
        email,
        password,
        country_code,
        phone_code,
    })
}

/// Process environment wins over the env file for optional video settings.
fn env_setting(map: &BTreeMap<String, String>, key: &str) -> Option<String> {
    if let Ok(v) = std::env::var(key) {
        if !v.is_empty() {
            return Some(v);
        }
    }
    map.get(key).cloned().filter(|s| !s.is_empty())
}

fn load_video_config(map: &BTreeMap<String, String>) -> VideoConfig {
    let rtsp_url = env_setting(map, "RTSP_URL")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let rtsp_username = env_setting(map, "RTSP_USERNAME")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "admin".to_string());
    let rtsp_password = env_setting(map, "RTSP_PASSWORD");
    let camera_ip_fallback = env_setting(map, "CAMERA_IP")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ffmpeg = env_setting(map, "FFMPEG")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/bin/ffmpeg".to_string());
    VideoConfig {
        rtsp_url,
        rtsp_username,
        rtsp_password,
        camera_ip_fallback,
        ffmpeg,
    }
}

fn load_config(path: &Path) -> Result<(Creds, VideoConfig)> {
    let map = load_env_map(path)?;
    let creds = parse_creds(&map)?;
    let video = load_video_config(&map);
    Ok((creds, video))
}

/// Percent-encode RTSP userinfo so every delimiter (@ : / ? # % ...) is safe.
fn percent_encode_userinfo(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char)
            }
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    out
}

fn build_rtsp_url(video: &VideoConfig, camera_ip: Option<&str>) -> std::result::Result<String, String> {
    if let Some(url) = video.rtsp_url.as_deref().filter(|s| !s.is_empty()) {
        return Ok(url.to_string());
    }
    let Some(password) = video.rtsp_password.as_deref().filter(|s| !s.is_empty()) else {
        return Err("RTSP_PASSWORD not set".to_string());
    };
    let ip = camera_ip
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| video.camera_ip_fallback.clone())
        .ok_or_else(|| "camera IP unavailable".to_string())?;
    Ok(format!(
        "rtsp://{}:{}@{}:8554/Streaming/Channels/101",
        percent_encode_userinfo(&video.rtsp_username),
        percent_encode_userinfo(password),
        ip
    ))
}

// ---------------------------------------------------------------------------
// Crypto helpers
// ---------------------------------------------------------------------------

fn debug_on() -> bool {
    std::env::var("IEGEEK_DEBUG")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

/// Opt-in non-sensitive diagnostics (IEGEEK_DEBUG=1). Never pass secrets,
/// tokens, signatures, SNs, emails, device IDs or full URLs here.
fn debug_log(msg: impl AsRef<str>) {
    if debug_on() {
        eprintln!("[debug] {}", msg.as_ref());
    }
}

fn now_ms() -> i64 {
    Local::now().timestamp_millis()
}

fn random_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut buf = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_le_bytes(buf);
        }
    }
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    t ^ n.wrapping_mul(0x9e3779b97f4a7c15)
}

fn hmac_sha1_b64(message: &str, key: &str) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    STANDARD.encode(mac.finalize().into_bytes())
}

fn md5_hex(text: &str) -> String {
    format!("{:x}", Md5::digest(text.as_bytes()))
}

fn b64_decode_padded(s: &str) -> Result<Vec<u8>> {
    let trimmed = s.trim();
    let rem = trimmed.len() % 4;
    if rem == 1 {
        return Err(anyhow!("base64 decode failed"));
    }
    let mut padded = trimmed.to_string();
    if rem != 0 {
        padded.extend(std::iter::repeat('=').take(4 - rem));
    }
    STANDARD
        .decode(padded.as_bytes())
        .map_err(|_| anyhow!("base64 decode failed"))
}

/// DES-CBC PKCS7 password encryption, base64 output.
fn des_encrypt(plaintext: &str) -> Result<String> {
    let data = plaintext.as_bytes();
    let mut buf = vec![0u8; data.len() + 16];
    buf[..data.len()].copy_from_slice(data);
    let enc = cbc::Encryptor::<des::Des>::new_from_slices(&DES_KEY[..8], DES_IV)
        .map_err(|_| anyhow!("DES init failed"))?;
    let ct = enc
        .encrypt_padded_mut::<Pkcs7>(&mut buf, data.len())
        .map_err(|_| anyhow!("DES encrypt failed"))?;
    Ok(STANDARD.encode(ct))
}

/// AES-CBC PKCS7 encryption with key = iv = key_str (16 ASCII bytes).
fn aes_encrypt(plaintext: &str, key_str: &str) -> Result<String> {
    let key = key_str.as_bytes();
    if key.len() != 16 {
        return Err(anyhow!("AES key length error"));
    }
    let data = plaintext.as_bytes();
    let mut buf = vec![0u8; data.len() + 16];
    buf[..data.len()].copy_from_slice(data);
    let enc = cbc::Encryptor::<aes::Aes128>::new_from_slices(key, key)
        .map_err(|_| anyhow!("AES init failed"))?;
    let ct = enc
        .encrypt_padded_mut::<Pkcs7>(&mut buf, data.len())
        .map_err(|_| anyhow!("AES encrypt failed"))?;
    Ok(STANDARD.encode(ct))
}

/// AES-CBC PKCS7 decryption with key = iv = key_str (16 ASCII bytes).
fn aes_decrypt(cipher_b64: &str, key_str: &str) -> Result<String> {
    let key = key_str.as_bytes();
    if key.len() != 16 {
        return Err(anyhow!("AES key length error"));
    }
    let mut buf = b64_decode_padded(cipher_b64)?;
    if buf.is_empty() || buf.len() % 16 != 0 {
        return Err(anyhow!("AES ciphertext length error"));
    }
    let dec = cbc::Decryptor::<aes::Aes128>::new_from_slices(key, key)
        .map_err(|_| anyhow!("AES init failed"))?;
    let plain = dec
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| anyhow!("AES decrypt failed"))?;
    String::from_utf8(plain.to_vec()).map_err(|_| anyhow!("AES plaintext not UTF-8"))
}

fn encode_user_account(
    email: &str,
    api_path: &str,
    timestamp_ms: i64,
    partner_id: &str,
    ttid: &str,
) -> Result<String> {
    let raw_key = format!("{}{}{}{}", api_path, partner_id, ttid, timestamp_ms);
    let key_b64 = STANDARD.encode(raw_key.as_bytes());
    let key16 = key_b64
        .get(..16)
        .ok_or_else(|| anyhow!("account key length error"))?;
    aes_encrypt(email, key16)
}

fn decrypt_platform_signature(
    signature: &str,
    expire_time: &str,
    user_id: &str,
) -> Result<(String, String)> {
    let key_temp = format!("{}{}{}{}", user_id, PARTNER_ID, TTID, expire_time);
    let key_b64 = STANDARD.encode(key_temp.as_bytes());
    let key_b64 = key_b64.trim_end_matches('=');
    let key16 = key_b64
        .get(..16)
        .ok_or_else(|| anyhow!("platform key length error"))?;
    let decrypted = aes_decrypt(signature, key16)?;
    let info_b64 = decrypted.split('-').next().unwrap_or("");
    let bytes = b64_decode_padded(info_b64)?;
    let info: Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("platform signature JSON failed"))?;
    let access_id = info
        .get("accessid")
        .and_then(scalar_string)
        .ok_or_else(|| anyhow!("platform signature missing accessid"))?;
    let access_key = info
        .get("accesskey")
        .and_then(scalar_string)
        .ok_or_else(|| anyhow!("platform signature missing accesskey"))?;
    Ok((access_id, access_key))
}

fn password_variants(password: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![password.to_string()];
    let mut push = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if password.contains('\'') {
        push(password.replace('\'', "\u{2019}"));
    }
    if password.contains('\u{2019}') {
        push(password.replace('\u{2019}', "'"));
    }
    if password.contains('\u{2018}') {
        push(password.replace('\u{2018}', "'"));
    }
    out
}

fn scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn value_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn result_code(data: &Value) -> String {
    data.get("resultCode")
        .and_then(scalar_string)
        .unwrap_or_default()
}

fn format_sn(sn: &str) -> String {
    if sn.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = sn.chars().collect();
    if chars.len() == 9 {
        format!("0000000{}", sn)
    } else {
        chars.into_iter().skip(4).collect()
    }
}

// ---------------------------------------------------------------------------
// Device discovery helpers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Device {
    dev_id: String,
    sn_num: String,
    signature: Option<String>,
    t: Option<String>,
    category: String,
}

fn category_by_key(key: &str) -> Option<&'static str> {
    DEVICE_CATEGORIES
        .iter()
        .find(|c| c.eq_ignore_ascii_case(key))
        .copied()
}

fn add_device(
    value: &Value,
    category: Option<&str>,
    home_id: Option<&str>,
    out: &mut Vec<Device>,
) {
    let _ = home_id;
    let Some(obj) = value.as_object() else {
        return;
    };
    let Some(dev_id_val) = obj.get("deviceID") else {
        return;
    };
    if dev_id_val.is_null() {
        return;
    }
    let Some(dev_id) = scalar_string(dev_id_val) else {
        return;
    };
    let Some(sn_num) = obj.get("snNum").and_then(scalar_string) else {
        return;
    };
    if sn_num.is_empty() {
        return;
    }
    let category = match category {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => {
            let dev_type = obj.get("devTypeID").and_then(value_to_i64).unwrap_or(0);
            if dev_type == 5 {
                "snap".to_string()
            } else {
                "ipc".to_string()
            }
        }
    };
    let signature = obj
        .get("deviceSignature")
        .and_then(scalar_string)
        .filter(|s| !s.is_empty());
    let t = obj
        .get("t")
        .and_then(scalar_string)
        .filter(|s| !s.is_empty());
    let dev = Device {
        dev_id: dev_id.clone(),
        sn_num,
        signature,
        t,
        category,
    };
    if let Some(pos) = out.iter().position(|d| d.dev_id == dev_id) {
        out[pos] = dev;
    } else {
        out.push(dev);
    }
}

fn walk_devices(
    node: &Value,
    category: Option<&str>,
    home_id: Option<&str>,
    out: &mut Vec<Device>,
) {
    match node {
        Value::Array(items) => {
            for item in items {
                add_device(item, category, home_id, out);
                walk_devices(item, category, home_id, out);
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                let child_category = category_by_key(key);
                if let (Some(cc), Value::Array(items)) = (child_category, value) {
                    for item in items {
                        add_device(item, Some(cc), home_id, out);
                    }
                    continue;
                }
                if key == "deviceList" {
                    if let Value::Array(items) = value {
                        for item in items {
                            add_device(item, category, home_id, out);
                        }
                        continue;
                    }
                }
                walk_devices(value, child_category.or(category), home_id, out);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Meari HTTP client
// ---------------------------------------------------------------------------

struct MeariClient {
    http: reqwest::Client,
    creds: Creds,
    api_server: String,
    user_id: Option<String>,
    user_token: Option<String>,
    openapi_server: String,
    platform_domain: String,
    access_id: String,
    access_key: String,
    access_source: &'static str,
    devices: Vec<Device>,
}

fn form_encode(params: &BTreeMap<String, String>) -> String {
    fn encode(s: &str) -> String {
        let mut out = String::new();
        for b in s.as_bytes() {
            match *b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(*b as char)
                }
                b' ' => out.push('+'),
                other => out.push_str(&format!("%{:02X}", other)),
            }
        }
        out
    }
    params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn req_err(e: &reqwest::Error) -> anyhow::Error {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else {
        "transport"
    };
    anyhow!("HTTP request failed ({})", kind)
}

fn ca_headers(path: &str, user_token: Option<&str>) -> Vec<(String, String)> {
    let ts = now_ms().to_string();
    let nonce = format!("{:06}", 100000 + random_u64() % 900000);
    let (ca_key, sign_key) = match user_token {
        Some(t) if !t.is_empty() => (t, t),
        _ => (DEFAULT_CA_KEY, DEFAULT_CA_SECRET),
    };
    let msg = format!(
        "api=/ppstrongs/{}|X-Ca-Key={}|X-Ca-Timestamp={}|X-Ca-Nonce={}",
        path, ca_key, ts, nonce
    );
    let sign = hmac_sha1_b64(&msg, sign_key);
    vec![
        ("X-Ca-Timestamp".to_string(), ts),
        ("X-Ca-Key".to_string(), ca_key.to_string()),
        ("X-Ca-Nonce".to_string(), nonce),
        ("X-Ca-Sign".to_string(), sign),
    ]
}

fn parse_host(value: &str) -> String {
    let raw = value.trim().to_lowercase();
    if raw.is_empty() {
        return raw;
    }
    if let Some((_, rest)) = raw.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_port.split(':').next().unwrap_or(host_port);
        host.to_string()
    } else {
        raw
    }
}

fn region_code(hints: &[&str]) -> Option<String> {
    for hint in hints {
        if hint.is_empty() {
            continue;
        }
        let host = parse_host(hint).replace('-', ".");
        for part in host.split('.') {
            if matches!(part, "eu" | "us" | "as" | "cn") {
                return Some(part.to_string());
            }
            if part.len() >= 4 && part.get(2..) == Some("ce") {
                let prefix = &part[..2];
                if matches!(prefix, "eu" | "us" | "as" | "cn") {
                    return Some(prefix.to_string());
                }
            }
        }
    }
    None
}

impl MeariClient {
    fn new(creds: Creds) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|_| anyhow!("HTTP client init failed"))?;
        Ok(Self {
            http,
            creds,
            api_server: String::new(),
            user_id: None,
            user_token: None,
            openapi_server: String::new(),
            platform_domain: String::new(),
            access_id: String::new(),
            access_key: String::new(),
            access_source: "none",
            devices: Vec::new(),
        })
    }

    async fn send_get(
        &self,
        base: &str,
        path: &str,
        params: &BTreeMap<String, String>,
        headers: &[(String, String)],
    ) -> Result<Value> {
        let mut url = format!("{}{}", base, path);
        if !params.is_empty() {
            url.push('?');
            url.push_str(&form_encode(params));
        }
        let mut rb = self.http.get(&url);
        for (k, v) in headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let resp = rb.send().await.map_err(|e| req_err(&e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!("HTTP status {}", status.as_u16()));
        }
        resp.json::<Value>()
            .await
            .map_err(|_| anyhow!("invalid JSON response"))
    }

    async fn send_post(
        &self,
        base: &str,
        path: &str,
        params: &BTreeMap<String, String>,
        headers: &[(String, String)],
    ) -> Result<Value> {
        let url = format!("{}{}", base, path);
        let mut rb = self
            .http
            .post(&url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_encode(params));
        for (k, v) in headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let resp = rb.send().await.map_err(|e| req_err(&e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!("HTTP status {}", status.as_u16()));
        }
        resp.json::<Value>()
            .await
            .map_err(|_| anyhow!("invalid JSON response"))
    }

    fn apply_platform_defaults(&mut self) {
        let code = region_code(&[
            self.api_server.as_str(),
            self.openapi_server.as_str(),
            self.platform_domain.as_str(),
        ]);
        if let Some(code) = code {
            let suffix = format!("{}ce", code);
            if self.openapi_server.is_empty() {
                self.openapi_server = format!("https://openapi-{}.mearicloud.com", suffix);
            }
            if self.platform_domain.is_empty() {
                self.platform_domain = format!("{}.mearicloud.com", suffix);
            }
        }
    }

    fn base_params(&self) -> BTreeMap<String, String> {
        let now = Local::now();
        let ts = now.timestamp_millis();
        let ms = ts.rem_euclid(1000);
        let tz_west = -now.offset().local_minus_utc();
        let tz_hours = tz_west.div_euclid(-3600);
        let sign = format!("{:+03}:00", tz_hours);
        let ts_str = format!(
            "{}.{:03}GMT{}",
            now.format("%Y-%m-%dT%H:%M:%S"),
            ms,
            sign
        );
        let mut params = BTreeMap::new();
        params.insert("phoneType".to_string(), PHONE_TYPE.to_string());
        params.insert("sourceApp".to_string(), SOURCE_APP.to_string());
        params.insert("appVer".to_string(), APP_VER.to_string());
        params.insert("appVerCode".to_string(), APP_VER_CODE.to_string());
        params.insert("lngType".to_string(), "en".to_string());
        params.insert("t".to_string(), ts.to_string());
        params.insert("countryCode".to_string(), self.creds.country_code.clone());
        params.insert("phoneCode".to_string(), self.creds.phone_code.clone());
        params.insert("signatureMethod".to_string(), "HMAC-SHA1".to_string());
        params.insert("signatureVersion".to_string(), "1.0".to_string());
        params.insert("signatureNonce".to_string(), ts.to_string());
        params.insert("timestamp".to_string(), ts_str);
        if let Some(uid) = &self.user_id {
            if !uid.is_empty() {
                params.insert("userID".to_string(), uid.clone());
            }
        }
        params
    }

    fn signed_request_prep(
        &self,
        path: &str,
        extra: &BTreeMap<String, String>,
    ) -> Result<(BTreeMap<String, String>, Vec<(String, String)>)> {
        let mut params = self.base_params();
        for (k, v) in extra {
            params.insert(k.clone(), v.clone());
        }
        let token = self
            .user_token
            .clone()
            .ok_or_else(|| anyhow!("not logged in"))?;
        let content = params
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("&");
        let signature = hmac_sha1_b64(&content, &token);
        params.insert("signature".to_string(), signature);
        let headers = ca_headers(path, self.user_token.as_deref());
        Ok((params, headers))
    }

    async fn signed_get(
        &self,
        path: &str,
        extra: &BTreeMap<String, String>,
    ) -> Result<Value> {
        let (params, headers) = self.signed_request_prep(path, extra)?;
        let base = self.api_server.clone();
        self.send_get(&base, path, &params, &headers).await
    }

    async fn signed_post(
        &self,
        path: &str,
        extra: &BTreeMap<String, String>,
    ) -> Result<Value> {
        let (params, headers) = self.signed_request_prep(path, extra)?;
        let base = self.api_server.clone();
        self.send_post(&base, path, &params, &headers).await
    }

    async fn redirect(&mut self) -> Result<()> {
        let ts = now_ms();
        let nonce = format!("{:08}", random_u64() % 100_000_000);
        let sign = md5_hex(&format!("GET|/ppstrongs/redirect|{}|apis.meari.com.cn", ts));
        let path = "/ppstrongs/redirect";
        let user_account = encode_user_account(
            &self.creds.email,
            path,
            ts,
            PARTNER_ID,
            TTID,
        )?;
        let mut params = BTreeMap::new();
        params.insert("t".to_string(), ts.to_string());
        params.insert("localTime".to_string(), ts.to_string());
        params.insert("nonce".to_string(), nonce);
        params.insert("sign".to_string(), sign);
        params.insert("partnerId".to_string(), PARTNER_ID.to_string());
        params.insert("phoneType".to_string(), PHONE_TYPE.to_string());
        params.insert("sourceApp".to_string(), SOURCE_APP.to_string());
        params.insert("appVer".to_string(), APP_VER.to_string());
        params.insert("appVerCode".to_string(), APP_VER_CODE.to_string());
        params.insert("countryCode".to_string(), self.creds.country_code.clone());
        params.insert("phoneCode".to_string(), self.creds.phone_code.clone());
        params.insert("lngType".to_string(), "en".to_string());
        params.insert("userAccount".to_string(), user_account);
        let headers = ca_headers(path, self.user_token.as_deref());
        let data = self.send_get(REDIRECT_URL, path, &params, &headers).await?;
        let rc = result_code(&data);
        if rc != "1001" {
            return Err(anyhow!("redirect failed (resultCode {})", rc));
        }
        let result = data
            .get("result")
            .and_then(|v| v.as_object())
            .ok_or_else(|| anyhow!("redirect response missing result"))?;
        let api_server = result
            .get("apiServer")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("redirect response missing apiServer"))?
            .to_string();
        let country = result
            .get("countryCode")
            .and_then(scalar_string)
            .filter(|s| !s.is_empty());
        self.api_server = api_server;
        if let Some(cc) = country {
            self.creds.country_code = cc;
        }
        self.apply_platform_defaults();
        debug_log(format!(
            "redirect rc={} api_host={} api_scheme_https={} openapi_host={} platform_host={}",
            rc,
            parse_host(&self.api_server),
            self.api_server.starts_with("https://"),
            parse_host(&self.openapi_server),
            parse_host(&self.platform_domain)
        ));
        Ok(())
    }

    async fn do_login(&mut self) -> Result<()> {
        let path = "/meari/app/login";
        let mut last_code = String::new();
        for candidate in password_variants(&self.creds.password) {
            let ts = now_ms();
            let user_account = encode_user_account(
                &self.creds.email,
                path,
                ts,
                PARTNER_ID,
                TTID,
            )?;
            let password = des_encrypt(&candidate)?;
            let mut params = BTreeMap::new();
            params.insert("phoneType".to_string(), PHONE_TYPE.to_string());
            params.insert("sourceApp".to_string(), SOURCE_APP.to_string());
            params.insert("appVer".to_string(), APP_VER.to_string());
            params.insert("appVerCode".to_string(), APP_VER_CODE.to_string());
            params.insert("countryCode".to_string(), self.creds.country_code.clone());
            params.insert("phoneCode".to_string(), self.creds.phone_code.clone());
            params.insert("lngType".to_string(), "en".to_string());
            params.insert("t".to_string(), ts.to_string());
            params.insert("userAccount".to_string(), user_account);
            params.insert("localTime".to_string(), ts.to_string());
            params.insert("password".to_string(), password);
            params.insert("iotType".to_string(), "4".to_string());
            params.insert("equipmentNo".to_string(), " ".to_string());
            let headers = ca_headers(path, self.user_token.as_deref());
            let base = self.api_server.clone();
            let data = self.send_post(&base, path, &params, &headers).await?;
            let rc = result_code(&data);
            if rc == "1001" {
                let result = data
                    .get("result")
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| anyhow!("login response missing result"))?;
                let user_id = result.get("userID").and_then(scalar_string);
                let token = result
                    .get("userToken")
                    .and_then(scalar_string)
                    .filter(|s| !s.is_empty());
                let (Some(user_id), Some(token)) = (user_id, token) else {
                    return Err(anyhow!("login response missing fields"));
                };
                let uid_type = match result.get("userID") {
                    Some(Value::Number(_)) => "number",
                    Some(Value::String(_)) => "string",
                    Some(Value::Null) => "null",
                    Some(_) => "other",
                    None => "missing",
                };
                let pf_key = result
                    .get("iot")
                    .and_then(|v| v.get("pfKey"))
                    .and_then(|v| v.as_object());
                let flag = |name: &str| {
                    pf_key
                        .and_then(|p| p.get(name))
                        .map(|v| match v {
                            Value::String(s) => !s.is_empty(),
                            Value::Null => false,
                            _ => true,
                        })
                        .unwrap_or(false)
                };
                debug_log(format!(
                    "login resultCode={} uid_type={} token_len={} result_has_iot={} pfKey_present={} pf_accessid={} pf_accesskey={} pf_openapiDomain={} pf_platformDomain={}",
                    rc,
                    uid_type,
                    token.len(),
                    result.get("iot").map(|v| v.is_object()).unwrap_or(false),
                    pf_key.is_some(),
                    flag("accessid"),
                    flag("accesskey"),
                    flag("openapiDomain"),
                    flag("platformDomain")
                ));
                self.user_id = Some(user_id);
                self.user_token = Some(token);
                self.apply_login_iot_config(result);
                return Ok(());
            }
            last_code = rc;
        }
        Err(anyhow!("login failed (resultCode {})", last_code))
    }

    fn apply_login_iot_config(&mut self, result: &Map<String, Value>) {
        if let Some(iot) = result.get("iot").and_then(|v| v.as_object()) {
            if let Some(pf) = iot.get("pfKey").and_then(|v| v.as_object()) {
                if let Some(s) = pf
                    .get("accessid")
                    .and_then(scalar_string)
                    .filter(|s| !s.is_empty())
                {
                    self.access_id = s;
                    self.access_source = "login_pfKey";
                }
                if let Some(s) = pf
                    .get("accesskey")
                    .and_then(scalar_string)
                    .filter(|s| !s.is_empty())
                {
                    self.access_key = s;
                    self.access_source = "login_pfKey";
                }
                if let Some(s) = pf
                    .get("openapiDomain")
                    .and_then(scalar_string)
                    .filter(|s| !s.is_empty())
                {
                    self.openapi_server = s;
                }
                if let Some(s) = pf
                    .get("platformDomain")
                    .and_then(scalar_string)
                    .filter(|s| !s.is_empty())
                {
                    self.platform_domain = s;
                }
            }
        }
        self.apply_platform_defaults();
    }

    async fn get_iot_config(&mut self) -> Result<()> {
        let path = "/v2/app/config/pf/init";
        let mut extra = BTreeMap::new();
        extra.insert("iotType".to_string(), "4".to_string());
        let data = self.signed_get(path, &extra).await?;
        let rc = result_code(&data);
        if rc == "1023" {
            debug_log(format!(
                "pf_init rc=1023 (defaults path) openapi_host={} access_source={}",
                parse_host(&self.openapi_server),
                self.access_source
            ));
            self.apply_platform_defaults();
            return Ok(());
        }
        if rc != "1001" {
            debug_log(format!("pf_init rc={} (error)", rc));
            return Err(anyhow!("IoT config failed (resultCode {})", rc));
        }
        let result = data
            .get("result")
            .and_then(|v| v.as_object())
            .ok_or_else(|| anyhow!("IoT config response missing result"))?;
        let pf_obj = result.get("pfApi").and_then(|v| v.as_object());
        let openapi_dom_present = pf_obj
            .and_then(|p| p.get("openapi"))
            .and_then(|o| o.get("domain"))
            .and_then(|d| d.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let platform_obj = pf_obj
            .and_then(|p| p.get("platform"))
            .and_then(|o| o.as_object());
        let platform_dom_present = platform_obj
            .and_then(|p| p.get("domain"))
            .and_then(|d| d.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let sig_present = platform_obj
            .and_then(|p| p.get("signature"))
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let expire_type = match platform_obj.and_then(|p| p.get("expireTime")) {
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(Value::Null) => "null",
            Some(_) => "other",
            None => "missing",
        };
        let uid_present = self
            .user_id
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        debug_log(format!(
            "pf_init rc=1001 pfApi_present={} openapi_domain_present={} platform_present={} platform_domain_present={} platform_sig_present={} expireType={} uid_present={} openapi_host_before={}",
            pf_obj.is_some(),
            openapi_dom_present,
            platform_obj.is_some(),
            platform_dom_present,
            sig_present,
            expire_type,
            uid_present,
            parse_host(&self.openapi_server)
        ));
        if let Some(pf) = pf_obj {
            if let Some(domain) = pf
                .get("openapi")
                .and_then(|v| v.get("domain"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                self.openapi_server = domain.to_string();
            }
            if let Some(platform) = pf.get("platform").and_then(|v| v.as_object()) {
                if let Some(domain) = platform
                    .get("domain")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    self.platform_domain = domain.to_string();
                }
                let signature = platform.get("signature").and_then(|v| v.as_str());
                let expire_time = platform
                    .get("expireTime")
                    .and_then(scalar_string)
                    .unwrap_or_default();
                if let (Some(sig), Some(uid)) = (signature.filter(|s| !s.is_empty()), self.user_id.as_deref()) {
                    if !expire_time.is_empty() {
                        let (access_id, access_key) =
                            decrypt_platform_signature(sig, &expire_time, uid)?;
                        self.access_id = access_id;
                        self.access_key = access_key;
                        self.access_source = "pf_init";
                        debug_log("pf_init platform signature decrypted ok");
                    } else {
                        debug_log("pf_init platform signature skipped: expireTime empty");
                    }
                } else {
                    debug_log(format!(
                        "pf_init platform signature skipped: sig_present={} uid_present={}",
                        signature.filter(|s| !s.is_empty()).is_some(),
                        self.user_id.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
                    ));
                }
            }
        }
        self.apply_platform_defaults();
        debug_log(format!(
            "pf_init done access_source={} access_id_len={} access_key_len={} openapi_host={} openapi_https={} platform_host={}",
            self.access_source,
            self.access_id.len(),
            self.access_key.len(),
            parse_host(&self.openapi_server),
            self.openapi_server.starts_with("https://"),
            parse_host(&self.platform_domain)
        ));
        Ok(())
    }

    async fn get_devices(&mut self) -> Result<()> {
        let mut devices: Vec<Device> = Vec::new();
        let mut extra = BTreeMap::new();
        extra.insert("funSwitch".to_string(), "1".to_string());
        match self.signed_post("/v1/app/device/info/get", &extra).await {
            Ok(payload) => {
                let rc = result_code(&payload);
                if rc == "1001" {
                    walk_devices(&payload, None, None, &mut devices);
                }
                debug_log(format!(
                    "device_info_get rc={} collected={}",
                    rc,
                    devices.len()
                ));
            }
            Err(e) => debug_log(format!("device_info_get error={}", e)),
        }
        let empty = BTreeMap::new();
        match self.signed_get("/v1/app/home/list", &empty).await {
            Ok(data) => {
                let rc = result_code(&data);
                let homes = data
                    .get("result")
                    .and_then(|r| r.get("homes"))
                    .and_then(|h| h.as_array());
                debug_log(format!(
                    "home_list rc={} homes={}",
                    rc,
                    homes.map(|h| h.len()).unwrap_or(0)
                ));
                if rc == "1001" {
                    if let Some(homes) = homes {
                        for home in homes {
                            let Some(home_id) = home
                                .get("homeID")
                                .and_then(scalar_string)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            let mut extra = BTreeMap::new();
                            extra.insert("homeID".to_string(), home_id.clone());
                            extra.insert("funSwitch".to_string(), "1".to_string());
                            match self
                                .signed_get("/v1/app/home/join/device/list", &extra)
                                .await
                            {
                                Ok(hd) => {
                                    let hrc = result_code(&hd);
                                    let mut home_devices = Vec::new();
                                    if hrc == "1001" || hrc == "1107" {
                                        walk_devices(&hd, None, Some(&home_id), &mut home_devices);
                                        let collected_count = home_devices.len();
                                        for dev in home_devices {
                                            if let Some(pos) = devices
                                                .iter()
                                                .position(|d| d.dev_id == dev.dev_id)
                                            {
                                                devices[pos] = dev;
                                            } else {
                                                devices.push(dev);
                                            }
                                        }
                                        debug_log(format!(
                                            "home_devices rc={} collected={} total_after={}",
                                            hrc,
                                            collected_count,
                                            devices.len()
                                        ));
                                    } else {
                                        debug_log(format!(
                                            "home_devices rc={} collected=0 total_after={}",
                                            hrc,
                                            devices.len()
                                        ));
                                    }
                                }
                                Err(e) => debug_log(format!("home_devices error={}", e)),
                            }
                        }
                    }
                }
            }
            Err(e) => debug_log(format!("home_list error={}", e)),
        }
        if devices.is_empty() {
            return Err(anyhow!("no devices found"));
        }
        for (i, d) in devices.iter().enumerate() {
            debug_log(format!(
                "device[{}] category={} sig_present={} sig_len={} t_present={} t_len={} t_all_digits={} sn_len={} dev_id_len={}",
                i,
                d.category,
                d.signature.is_some(),
                d.signature.as_ref().map(|s| s.len()).unwrap_or(0),
                d.t.is_some(),
                d.t.as_ref().map(|s| s.len()).unwrap_or(0),
                d.t.as_ref().map(|s| s.chars().all(|c| c.is_ascii_digit())).unwrap_or(false),
                d.sn_num.len(),
                d.dev_id.len()
            ));
        }
        self.devices = devices;
        Ok(())
    }

    async fn login(&mut self) -> Result<()> {
        self.redirect().await?;
        self.do_login().await?;
        self.get_iot_config().await?;
        self.get_devices().await?;
        Ok(())
    }

    fn select_device(&self) -> Result<&Device> {
        if let Some(dev) = self
            .devices
            .iter()
            .find(|d| d.category.eq_ignore_ascii_case("light"))
        {
            return Ok(dev);
        }
        self.devices
            .first()
            .ok_or_else(|| anyhow!("no devices found"))
    }

    async fn openapi_config(&self, dev: &Device, action: &str, iot: Value) -> Result<Value> {
        if self.openapi_server.is_empty() || self.access_id.is_empty() || self.access_key.is_empty()
        {
            return Err(anyhow!("OpenAPI credentials unavailable"));
        }
        let payload = json!({
            "code": 100001,
            "action": action,
            "name": "iot",
            "iot": iot,
        });
        let payload_str = payload.to_string();
        let params_b64 = STANDARD.encode(
            serde_json::to_vec(&payload).map_err(|_| anyhow!("JSON encode failed"))?,
        );
        let deviceid = format_sn(&dev.sn_num);
        let expires = (Local::now().timestamp() + 60).to_string();
        let sig_msg = format!(
            "GET\n\n\n{}\n/openapi/device/config\n{}",
            expires, action
        );
        let signature = hmac_sha1_b64(&sig_msg, &self.access_key);
        let mut query = BTreeMap::new();
        query.insert("action".to_string(), action.to_string());
        query.insert("params".to_string(), params_b64);
        query.insert("deviceid".to_string(), deviceid);
        // Reference: filtered reads (get_device_iot_values) omit target, while
        // set_device_iot_value sends target=server. With target=server on a
        // filtered get, the server returned stale lampActualStatus 1010=1
        // while the lamp was off; without target it returns 0 like Python.
        if action == "set" {
            query.insert("target".to_string(), "server".to_string());
        }
        if let Some(sig) = &dev.signature {
            if !sig.is_empty() {
                query.insert("token".to_string(), sig.clone());
                if let Some(uid) = &self.user_id {
                    query.insert("clientid".to_string(), uid.clone());
                }
                if let Some(t) = &dev.t {
                    if !t.is_empty() {
                        query.insert("t".to_string(), t.clone());
                    }
                }
            }
        }
        query.insert("accessid".to_string(), self.access_id.clone());
        query.insert("expires".to_string(), expires);
        query.insert("signature".to_string(), signature);
        let base = self.openapi_server.clone();
        debug_log(format!(
            "openapi_request action={} host={} base_https={} payload={} query_keys={:?} token_present={} clientid_present={} clientid_equals_userid={} t_present={} t_len={} access_source={} accessid_len={} access_key_len={} deviceid_len={} expires={} signature_len={}",
            action,
            parse_host(&base),
            base.starts_with("https://"),
            payload_str,
            query.keys().collect::<Vec<_>>(),
            query.contains_key("token"),
            query.contains_key("clientid"),
            query.get("clientid") == self.user_id.as_ref(),
            query.contains_key("t"),
            query.get("t").map(|s| s.len()).unwrap_or(0),
            self.access_source,
            self.access_id.len(),
            self.access_key.len(),
            query.get("deviceid").map(|s| s.len()).unwrap_or(0),
            query.get("expires").cloned().unwrap_or_default(),
            query.get("signature").map(|s| s.len()).unwrap_or(0)
        ));
        let resp = self
            .send_get(&base, "/openapi/device/config", &query, &[])
            .await?;
        debug_log(format!(
            "openapi_response action={} top_keys={:?} errid={:?} iot_key_count={}",
            action,
            resp.as_object()
                .map(|m| m.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default(),
            resp.get("errid").and_then(scalar_string),
            resp.get("iot")
                .and_then(|v| v.as_object())
                .map(|m| m.len())
                .unwrap_or(0)
        ));
        Ok(resp)
    }

    async fn get_iot(&self, dev: &Device, codes: &[&str]) -> Result<Map<String, Value>> {
        let iot = Value::Array(codes.iter().map(|c| Value::String(c.to_string())).collect());
        let resp = self.openapi_config(dev, "get", iot).await?;
        if let Some(errid) = resp.get("errid") {
            return Err(anyhow!(
                "OpenAPI device config failed (errid {})",
                scalar_string(errid).unwrap_or_default()
            ));
        }
        Ok(resp
            .get("iot")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default())
    }

    async fn set_iot_value(&self, dev: &Device, code: &str, value: Value) -> Result<bool> {
        let mut map = Map::new();
        map.insert(code.to_string(), value);
        let resp = self.openapi_config(dev, "set", Value::Object(map)).await?;
        if resp.get("errid").is_some() {
            return Ok(false);
        }
        Ok(resp.get("action").and_then(|v| v.as_str()) == Some("set"))
    }
}

// ---------------------------------------------------------------------------
// Status summary
// ---------------------------------------------------------------------------

const STATUS_CODES: &[&str] = &["54", "126", "167", "168", "169", "180", "185", "1010"];

fn parse_schedule(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Value::Null
            } else {
                serde_json::from_str::<Value>(trimmed)
                    .unwrap_or_else(|_| Value::String(s.clone()))
            }
        }
        Value::Null => Value::Null,
        other => other.clone(),
    }
}

fn build_summary(iot: &Map<String, Value>, rtsp_configured: bool) -> Value {
    let get = |code: &str| iot.get(code).cloned().unwrap_or(Value::Null);
    let schedule = parse_schedule(&get("169"));
    json!({
        "timezone": get("54"),
        "camera_ip": get("126"),
        "manual_lamp": get("167"),
        "brightness": get("168"),
        "schedule": schedule,
        "linkage": get("180"),
        "manual_duration": get("185"),
        "lamp_status": get("1010"),
        "rtsp_configured": rtsp_configured,
    })
}

async fn fetch_status_with_client(client: &MeariClient, rtsp_configured: bool) -> Result<Value> {
    let dev = client.select_device()?.clone();
    debug_log(format!(
        "status_selected category={} sig_present={} t_present={} t_len={} t_all_digits={} devices_total={}",
        dev.category,
        dev.signature.is_some(),
        dev.t.is_some(),
        dev.t.as_ref().map(|s| s.len()).unwrap_or(0),
        dev.t.as_ref().map(|s| s.chars().all(|c| c.is_ascii_digit())).unwrap_or(false),
        client.devices.len()
    ));
    let iot = client.get_iot(&dev, STATUS_CODES).await?;
    debug_log(format!(
        "status_iot_raw={}",
        Value::Object(iot.clone())
    ));
    Ok(build_summary(&iot, rtsp_configured))
}

/// CLI `status`: one-shot fresh client (not the serve session).
async fn fetch_status(creds: &Creds, rtsp_configured: bool) -> Result<Value> {
    let mut client = MeariClient::new(creds.clone())?;
    client.login().await?;
    fetch_status_with_client(&client, rtsp_configured).await
}

async fn fetch_camera_ip_with_client(client: &MeariClient) -> Result<String> {
    let dev = client.select_device()?.clone();
    let iot = client.get_iot(&dev, &["126"]).await?;
    iot.get("126")
        .and_then(scalar_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("camera IP unavailable"))
}

async fn set_lamp_with_client(client: &MeariClient, on: bool) -> Result<()> {
    let dev = client.select_device()?.clone();
    let ok = client
        .set_iot_value(&dev, "167", Value::from(if on { 1 } else { 0 }))
        .await?;
    if ok {
        Ok(())
    } else {
        Err(anyhow!("lamp set failed"))
    }
}

fn schedule_object_from_value(v: &Value) -> Result<Map<String, Value>> {
    let parsed = match v {
        Value::String(s) => serde_json::from_str::<Value>(s.trim())
            .map_err(|_| anyhow!("schedule unavailable"))?,
        Value::Object(_) => v.clone(),
        _ => return Err(anyhow!("schedule unavailable")),
    };
    match parsed {
        Value::Object(m) => Ok(m),
        _ => Err(anyhow!("schedule unavailable")),
    }
}

// ---------------------------------------------------------------------------
// Daily timer (pure helpers)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerAction {
    On,
    Off,
}

#[derive(Clone)]
struct TimerState {
    enabled: bool,
    on_time: NaiveTime,
    off_time: NaiveTime,
    reassert_minutes: u64,
    last_on: Option<DateTime<Local>>,
    last_off: Option<DateTime<Local>>,
    // Local calendar date on which an OFF was last sent. Guarantees at most one
    // OFF per day and lets 12:00 stay quiet after the morning OFF.
    last_off_sent_date: Option<NaiveDate>,
    // Set when startup reconcile saw lamp status 1010 == 1 but the OFF failed,
    // so the next tick retries even without a last_on timestamp.
    startup_lamp_on: bool,
    // Set on startup when enabled and on each enabled false -> true transition;
    // the timer worker claims and clears it to run exactly one reconcile.
    reconcile_pending: bool,
    // Runtime timer failure backoff (preserved across settings saves, reset on
    // success; not written to timer.conf).
    consecutive_timer_failures: u32,
    next_timer_attempt: Option<DateTime<Local>>,
}

/// Shared failure backoff sequence: 5m, 10m, 20m, 40m, then capped at 60m.
fn backoff_delay_minutes(consecutive_failures: u32) -> i64 {
    match consecutive_failures {
        0 => 0,
        1 => 5,
        2 => 10,
        3 => 20,
        4 => 40,
        _ => 60,
    }
}

/// Login/session backoff gate. Time is injected so it is pure and unit-testable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LoginGate {
    consecutive_failures: u32,
    next_login_not_before: Option<DateTime<Local>>,
}

impl LoginGate {
    fn login_allowed(&self, now: DateTime<Local>) -> bool {
        self.next_login_not_before
            .map_or(true, |limit| now >= limit)
    }

    fn record_login_failure(&mut self, now: DateTime<Local>) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let delay = backoff_delay_minutes(self.consecutive_failures);
        self.next_login_not_before = Some(now + chrono::Duration::minutes(delay));
    }

    fn record_login_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_login_not_before = None;
    }
}

fn timer_attempt_allowed(now: DateTime<Local>, next_attempt: Option<DateTime<Local>>) -> bool {
    next_attempt.map_or(true, |limit| now >= limit)
}

fn record_timer_failure(state: &mut TimerState, now: DateTime<Local>) {
    state.consecutive_timer_failures = state.consecutive_timer_failures.saturating_add(1);
    let delay = backoff_delay_minutes(state.consecutive_timer_failures);
    state.next_timer_attempt = Some(now + chrono::Duration::minutes(delay));
}

fn record_timer_success(state: &mut TimerState) {
    state.consecutive_timer_failures = 0;
    state.next_timer_attempt = None;
}

fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    NaiveTime::from_hms_opt(h, m, 0)
}

fn env_hhmm(name: &str, default: &str) -> NaiveTime {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => match parse_hhmm(&v) {
            Some(t) => t,
            None => {
                eprintln!("invalid {}; using default {}", name, default);
                parse_hhmm(default).expect("default time is valid")
            }
        },
        _ => parse_hhmm(default).expect("default time is valid"),
    }
}

/// Persisted/runtime timer settings (the four KEY=VALUE lines in timer.conf).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TimerSettings {
    enabled: bool,
    on_time: NaiveTime,
    off_time: NaiveTime,
    reassert_minutes: u64,
}

fn format_hhmm(t: NaiveTime) -> String {
    t.format("%H:%M").to_string()
}

fn serialize_timer_config(s: &TimerSettings) -> String {
    format!(
        "TIMER_ENABLED={}\nON_TIME={}\nOFF_TIME={}\nREASSERT_MINUTES={}\n",
        if s.enabled { 1 } else { 0 },
        format_hhmm(s.on_time),
        format_hhmm(s.off_time),
        s.reassert_minutes
    )
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ParsedTimerFile {
    enabled: Option<bool>,
    on_time: Option<NaiveTime>,
    off_time: Option<NaiveTime>,
    reassert_minutes: Option<u64>,
    invalid: Vec<&'static str>,
}

/// Parse timer.conf per-key. Valid keys override; invalid known values and
/// malformed lines are recorded in `invalid` (no values are stored); unknown
/// keys are ignored.
fn parse_timer_file(text: &str) -> ParsedTimerFile {
    let mut parsed = ParsedTimerFile::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            parsed.invalid.push("line");
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        match key {
            "TIMER_ENABLED" => match val {
                "0" => parsed.enabled = Some(false),
                "1" => parsed.enabled = Some(true),
                _ => parsed.invalid.push("TIMER_ENABLED"),
            },
            "ON_TIME" => match parse_hhmm(val) {
                Some(t) => parsed.on_time = Some(t),
                None => parsed.invalid.push("ON_TIME"),
            },
            "OFF_TIME" => match parse_hhmm(val) {
                Some(t) => parsed.off_time = Some(t),
                None => parsed.invalid.push("OFF_TIME"),
            },
            "REASSERT_MINUTES" => match val.parse::<u64>() {
                Ok(n) if (1..=1440).contains(&n) => parsed.reassert_minutes = Some(n),
                _ => parsed.invalid.push("REASSERT_MINUTES"),
            },
            _ => {}
        }
    }
    parsed
}

/// Pure precedence merge: env-derived base, then valid per-key file overrides.
fn merge_timer_settings(
    base: TimerSettings,
    file_text: &str,
) -> (TimerSettings, Vec<&'static str>) {
    let parsed = parse_timer_file(file_text);
    let mut out = base;
    if let Some(v) = parsed.enabled {
        out.enabled = v;
    }
    if let Some(v) = parsed.on_time {
        out.on_time = v;
    }
    if let Some(v) = parsed.off_time {
        out.off_time = v;
    }
    if let Some(v) = parsed.reassert_minutes {
        out.reassert_minutes = v;
    }
    (out, parsed.invalid)
}

fn timer_settings_from_env() -> TimerSettings {
    let enabled = std::env::var("TIMER_ENABLED")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let on_time = env_hhmm("ON_TIME", "17:00");
    let off_time = env_hhmm("OFF_TIME", "07:00");
    let reassert_minutes = match std::env::var("REASSERT_MINUTES") {
        Ok(v) if !v.trim().is_empty() => v.trim().parse::<u64>().unwrap_or_else(|_| {
            eprintln!("invalid REASSERT_MINUTES; using default 20");
            20
        }),
        _ => 20,
    };
    TimerSettings {
        enabled,
        on_time,
        off_time,
        reassert_minutes,
    }
}

/// Env vars are the base; an existing timer.conf overrides valid keys.
fn load_initial_timer_state(config_path: &Path) -> TimerState {
    let mut settings = timer_settings_from_env();
    match std::fs::read_to_string(config_path) {
        Ok(text) => {
            let (merged, invalid) = merge_timer_settings(settings, &text);
            for key in invalid {
                eprintln!("invalid {} in timer config; keeping env/default", key);
            }
            settings = merged;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => eprintln!("cannot read timer config; keeping env/default timer settings"),
    }
    TimerState {
        enabled: settings.enabled,
        on_time: settings.on_time,
        off_time: settings.off_time,
        reassert_minutes: settings.reassert_minutes,
        last_on: None,
        last_off: None,
        last_off_sent_date: None,
        startup_lamp_on: false,
        reconcile_pending: settings.enabled,
        consecutive_timer_failures: 0,
        next_timer_attempt: None,
    }
}

fn resolve_timer_config_path(env_path: &Path, override_value: Option<&str>) -> PathBuf {
    if let Some(v) = override_value.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(v);
    }
    let dir = env_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join("timer.conf")
}

/// Atomic save: write `<path>.tmp`, then rename over the target.
fn persist_timer_config(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[derive(Deserialize)]
struct TimerUpdateRequest {
    enabled: bool,
    on_time: String,
    off_time: String,
    #[serde(default)]
    reassert_minutes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidTimerUpdate {
    enabled: bool,
    on_time: NaiveTime,
    off_time: NaiveTime,
    reassert_minutes: Option<u64>,
}

/// Pure validation for POST /api/timer fields. `None` reassert_minutes means
/// keep the current value.
fn validate_timer_fields(
    enabled: bool,
    on_time: &str,
    off_time: &str,
    reassert_minutes: Option<u64>,
) -> Option<ValidTimerUpdate> {
    let on = parse_hhmm(on_time)?;
    let off = parse_hhmm(off_time)?;
    if on == off {
        return None;
    }
    if let Some(m) = reassert_minutes {
        if !(1..=1440).contains(&m) {
            return None;
        }
    }
    Some(ValidTimerUpdate {
        enabled,
        on_time: on,
        off_time: off,
        reassert_minutes,
    })
}

/// Apply a validated update in memory, preserving last_on/last_off/
/// last_off_sent_date/startup_lamp_on. Returns true on a false -> true
/// enabled transition (queues exactly one reconcile).
fn apply_valid_timer_update(state: &mut TimerState, update: &ValidTimerUpdate) -> bool {
    let was_enabled = state.enabled;
    state.enabled = update.enabled;
    state.on_time = update.on_time;
    state.off_time = update.off_time;
    if let Some(m) = update.reassert_minutes {
        state.reassert_minutes = m;
    }
    if !update.enabled {
        state.reconcile_pending = false;
    } else if !was_enabled {
        state.reconcile_pending = true;
    }
    !was_enabled && update.enabled
}

/// Worker-side gate: claim a pending activation reconcile exactly once.
fn take_reconcile_pending(enabled: bool, reconcile_pending: &mut bool) -> bool {
    if !enabled {
        *reconcile_pending = false;
        false
    } else if *reconcile_pending {
        *reconcile_pending = false;
        true
    } else {
        false
    }
}

/// Single-worker guard: at most one timer loop is spawned.
fn claim_timer_worker(flag: &AtomicBool) -> bool {
    flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Window is [on, off) for same-day windows, and [on, 24h) U [0, off) for
/// overnight windows (on > off). Equal times define an empty window.
fn in_window(t: NaiveTime, on: NaiveTime, off: NaiveTime) -> bool {
    if on < off {
        t >= on && t < off
    } else if on > off {
        t >= on || t < off
    } else {
        false
    }
}

/// Post-window region where an OFF is allowed:
/// - same-day: at/after today's OFF_TIME;
/// - overnight: between today's OFF_TIME and today's ON_TIME.
fn in_off_region(t: NaiveTime, on: NaiveTime, off: NaiveTime) -> bool {
    if on < off {
        t >= off
    } else if on > off {
        t >= off && t < on
    } else {
        false
    }
}

/// Local start of the window whose end is the OFF boundary we just crossed.
fn window_start_for_off(
    now: DateTime<Local>,
    on: NaiveTime,
    off: NaiveTime,
) -> Option<DateTime<Local>> {
    let today = now.date_naive();
    let t = now.time();
    if on < off {
        if t >= off {
            today
                .and_time(on)
                .and_local_timezone(Local)
                .earliest()
        } else {
            None
        }
    } else if on > off {
        if t >= off && t < on {
            today
                .pred_opt()?
                .and_time(on)
                .and_local_timezone(Local)
                .earliest()
        } else {
            today
                .and_time(on)
                .and_local_timezone(Local)
                .earliest()
        }
    } else {
        None
    }
}

/// Pure timer decision for one tick.
///
/// In window: ON when we have never sent ON, or the last ON was at least
/// `reassert_minutes` ago (or the clock moved backwards).
///
/// Out of window: OFF only once per local calendar day (tracked by
/// `last_off_sent_date`), only in the post-window region after today's OFF
/// boundary, and only when there is evidence the lamp may be on: either we sent
/// ON during the window that just ended (`last_on` at/after that window start,
/// after any later `last_off`), or startup reconcile saw lamp status 1010 == 1.
fn decide_action(
    now: DateTime<Local>,
    on: NaiveTime,
    off: NaiveTime,
    reassert_minutes: i64,
    last_on: Option<DateTime<Local>>,
    last_off: Option<DateTime<Local>>,
    last_off_sent_date: Option<NaiveDate>,
    startup_lamp_on: bool,
) -> Option<TimerAction> {
    let t = now.time();
    if in_window(t, on, off) {
        let due = match last_on {
            None => true,
            Some(lo) => {
                let elapsed = now.signed_duration_since(lo).num_seconds();
                elapsed < 0 || elapsed >= reassert_minutes.max(0) * 60
            }
        };
        return if due { Some(TimerAction::On) } else { None };
    }
    if !in_off_region(t, on, off) {
        return None;
    }
    if last_off_sent_date == Some(now.date_naive()) {
        return None;
    }
    let window_start = window_start_for_off(now, on, off)?;
    let on_during_window = match last_on {
        Some(lo) => lo >= window_start && last_off.map_or(true, |lf| lo > lf),
        None => false,
    };
    if startup_lamp_on || on_during_window {
        Some(TimerAction::Off)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// App state / server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AppState {
    creds: Arc<Creds>,
    video: Arc<VideoConfig>,
    timer: Arc<Mutex<TimerState>>,
    timer_config: Arc<PathBuf>,
    timer_worker_running: Arc<AtomicBool>,
    timer_notify: Arc<Notify>,
    session: Arc<Mutex<SessionState>>,
    camera_ip: Arc<Mutex<Option<String>>>,
}

fn timer_snapshot_from(t: &TimerState) -> Value {
    json!({
        "enabled": t.enabled,
        "on_time": format_hhmm(t.on_time),
        "off_time": format_hhmm(t.off_time),
        "last_on_rfc3339": t.last_on.as_ref().map(|d| d.to_rfc3339()),
        "last_off_rfc3339": t.last_off.as_ref().map(|d| d.to_rfc3339()),
    })
}

async fn timer_snapshot(timer: &Arc<Mutex<TimerState>>) -> Value {
    let t = timer.lock().await;
    timer_snapshot_from(&t)
}

/// Reused cloud session for serve mode plus login backoff state.
struct SessionState {
    client: Option<MeariClient>,
    gate: LoginGate,
}

/// Caller must hold the session lock. Reuses the stored client when present;
/// otherwise logs in only if the login gate allows it. Login failures are
/// recorded here; the caller's own operation failure is handled by
/// `finish_session_op`.
async fn ensure_session_client<'a>(
    guard: &'a mut SessionState,
    creds: &Creds,
) -> Result<&'a MeariClient> {
    if guard.client.is_some() {
        debug_log("session_reused");
        return Ok(guard.client.as_ref().expect("client checked"));
    }
    let now = Local::now();
    if !guard.gate.login_allowed(now) {
        debug_log("session_backoff_active");
        return Err(anyhow!("cloud login temporarily unavailable"));
    }
    let mut client = match MeariClient::new(creds.clone()) {
        Ok(c) => c,
        Err(e) => {
            guard.gate.record_login_failure(now);
            debug_log("session_login_failed");
            return Err(e);
        }
    };
    match client.login().await {
        Ok(()) => {
            guard.client = Some(client);
            guard.gate.record_login_success();
            debug_log("session_login_success");
            Ok(guard.client.as_ref().expect("just stored"))
        }
        Err(e) => {
            guard.gate.record_login_failure(Local::now());
            debug_log("session_login_failed");
            Err(e)
        }
    }
}

/// Caller must hold the session lock. On success: gate reset. On failure:
/// invalidate the stored client and record a login/session failure for backoff.
fn finish_session_op<T>(guard: &mut SessionState, result: Result<T>) -> Result<T> {
    match result {
        Ok(v) => {
            guard.gate.record_login_success();
            Ok(v)
        }
        Err(e) => {
            if guard.client.take().is_some() {
                debug_log("session_invalidated");
            }
            guard.gate.record_login_failure(Local::now());
            Err(e)
        }
    }
}

async fn session_fetch_status(state: &AppState) -> Result<Value> {
    let mut guard = state.session.lock().await;
    let result = {
        let client = ensure_session_client(&mut guard, &state.creds).await?;
        fetch_status_with_client(client, state.video.rtsp_configured()).await
    };
    finish_session_op(&mut guard, result)
}

async fn session_fetch_camera_ip(state: &AppState) -> Result<String> {
    let mut guard = state.session.lock().await;
    let result = {
        let client = ensure_session_client(&mut guard, &state.creds).await?;
        fetch_camera_ip_with_client(client).await
    };
    finish_session_op(&mut guard, result)
}

async fn session_set_lamp(state: &AppState, on: bool) -> Result<()> {
    let mut guard = state.session.lock().await;
    let result = {
        let client = ensure_session_client(&mut guard, &state.creds).await?;
        set_lamp_with_client(client, on).await
    };
    finish_session_op(&mut guard, result)
}

struct ApiError(StatusCode, String);

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_GATEWAY, e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn api_status(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let mut summary = session_fetch_status(&state).await?;
    if let Some(ip) = summary
        .get("camera_ip")
        .and_then(scalar_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        // Remember the camera IP so /stream.mjpeg does not need its own login.
        *state.camera_ip.lock().await = Some(ip);
    }
    let timer = timer_snapshot(&state.timer).await;
    if let Some(obj) = summary.as_object_mut() {
        obj.insert("timer".to_string(), timer);
    }
    Ok(Json(summary))
}

async fn api_timer(
    State(state): State<AppState>,
    payload: Result<Json<TimerUpdateRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST, "invalid timer settings".to_string());
    let Json(req) = payload.map_err(|_| invalid())?;
    let update = validate_timer_fields(
        req.enabled,
        &req.on_time,
        &req.off_time,
        req.reassert_minutes,
    )
    .ok_or_else(invalid)?;

    let mut t = state.timer.lock().await;
    let mut candidate = t.clone();
    apply_valid_timer_update(&mut candidate, &update);
    let settings = TimerSettings {
        enabled: candidate.enabled,
        on_time: candidate.on_time,
        off_time: candidate.off_time,
        reassert_minutes: candidate.reassert_minutes,
    };
    let text = serialize_timer_config(&settings);
    // Persist before touching in-memory state: a failed save leaves it unchanged.
    if persist_timer_config(&state.timer_config, &text).is_err() {
        return Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "timer settings save failed".to_string(),
        ));
    }
    let enabled_after = candidate.enabled;
    *t = candidate;
    let snapshot = timer_snapshot_from(&t);
    drop(t);

    if enabled_after {
        ensure_timer_worker(&state);
    } else if state.timer_worker_running.load(Ordering::Acquire) {
        state.timer_notify.notify_one();
    }
    Ok(Json(snapshot))
}

async fn stream_mjpeg(State(state): State<AppState>) -> Result<Response, ApiError> {
    if state.video.rtsp_url.is_none() && state.video.rtsp_password.is_none() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RTSP_PASSWORD not set".to_string(),
        ));
    }
    // Only log in to read camera IP (iot code 126) when a built RTSP URL is
    // needed and no recent /api/status call has cached it.
    let mut camera_ip: Option<String> = None;
    if state.video.rtsp_url.is_none() {
        if let Some(ip) = state.camera_ip.lock().await.clone() {
            camera_ip = Some(ip);
        } else {
            let res = session_fetch_camera_ip(&state).await;
            match res {
                Ok(ip) => {
                    *state.camera_ip.lock().await = Some(ip.clone());
                    camera_ip = Some(ip);
                }
                Err(_) if state.video.camera_ip_fallback.is_some() => camera_ip = None,
                Err(e) => return Err(ApiError(StatusCode::BAD_GATEWAY, e.to_string())),
            }
        }
    }
    let url = build_rtsp_url(&state.video, camera_ip.as_deref())
        .map_err(|msg| ApiError(StatusCode::SERVICE_UNAVAILABLE, msg))?;
    let mut cmd = tokio::process::Command::new(&state.video.ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-rtsp_transport")
        .arg("tcp")
        .arg("-i")
        .arg(&url)
        .arg("-an")
        .arg("-vf")
        .arg("scale=1280:-2,fps=12")
        .arg("-q:v")
        .arg("7")
        .arg("-f")
        .arg("mpjpeg")
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| {
        ApiError(
            StatusCode::BAD_GATEWAY,
            "ffmpeg failed to start".to_string(),
        )
    })?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        return Err(ApiError(
            StatusCode::BAD_GATEWAY,
            "ffmpeg stream unavailable".to_string(),
        ));
    };
    // Reap ffmpeg in the background; when the client disconnects the stdout pipe
    // closes, ffmpeg's next write fails and it exits.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    let stream = ReaderStream::new(stdout);
    let body = Body::from_stream(stream);
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "multipart/x-mixed-replace;boundary=ffmpeg")
        .header("Cache-Control", "no-store, no-cache, must-revalidate")
        .header("Pragma", "no-cache")
        .body(body)
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "response error".to_string(),
            )
        })
}

#[derive(Deserialize)]
struct LampRequest {
    on: bool,
}

async fn api_lamp(
    State(state): State<AppState>,
    Json(req): Json<LampRequest>,
) -> Result<Json<Value>, ApiError> {
    session_set_lamp(&state, req.on).await?;
    Ok(Json(json!({ "ok": true, "on": req.on })))
}

async fn api_schedule_toggle(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let mut guard = state.session.lock().await;
    let result: Result<Value> = {
        let client = ensure_session_client(&mut guard, &state.creds).await?;
        async {
            let dev = client.select_device()?.clone();
            let iot = client.get_iot(&dev, &["169"]).await?;
            let current = iot.get("169").cloned().unwrap_or(Value::Null);
            let mut obj = schedule_object_from_value(&current)?;
            if !obj.contains_key("from") {
                obj.insert("from".to_string(), json!("17:00"));
            }
            if !obj.contains_key("to") {
                obj.insert("to".to_string(), json!("07:00"));
            }
            obj.insert("enable".to_string(), json!(0));
            let off_str = serde_json::to_string(&Value::Object(obj.clone()))
                .map_err(|_| anyhow!("encode failed"))?;
            let ok0 = client
                .set_iot_value(&dev, "169", Value::String(off_str))
                .await?;
            if !ok0 {
                return Err(anyhow!("schedule disable failed"));
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            obj.insert("enable".to_string(), json!(1));
            let on_str = serde_json::to_string(&Value::Object(obj.clone()))
                .map_err(|_| anyhow!("encode failed"))?;
            let ok1 = client
                .set_iot_value(&dev, "169", Value::String(on_str))
                .await?;
            if !ok1 {
                return Err(anyhow!("schedule enable failed"));
            }
            Ok(json!({ "ok": true, "schedule": Value::Object(obj) }))
        }
        .await
    };
    finish_session_op(&mut guard, result).map(Json).map_err(ApiError::from)
}

async fn startup_reconcile(state: AppState) {
    let now = Local::now();
    {
        let t = state.timer.lock().await;
        if !t.enabled {
            return;
        }
        if !timer_attempt_allowed(now, t.next_timer_attempt) {
            debug_log("timer_backoff_active");
            return;
        }
    }
    let mut guard = state.session.lock().await;
    let result: Result<()> = {
        let client = match ensure_session_client(&mut guard, &state.creds).await {
            Ok(c) => c,
            Err(e) => {
                let mut t = state.timer.lock().await;
                record_timer_failure(&mut t, Local::now());
                drop(t);
                println!("{} timer reconcile error: {}", now.to_rfc3339(), e);
                return;
            }
        };
        async {
            let dev = client.select_device()?.clone();
            let iot = client.get_iot(&dev, &["167", "1010"]).await?;
            let lamp_on = iot
                .get("1010")
                .and_then(value_to_i64)
                .map(|v| v == 1)
                .unwrap_or(false);
            let (on_time, off_time) = {
                let t = state.timer.lock().await;
                (t.on_time, t.off_time)
            };
            if in_window(now.time(), on_time, off_time) {
                if !lamp_on {
                    let ok = client.set_iot_value(&dev, "167", Value::from(1)).await?;
                    if !ok {
                        return Err(anyhow!("ON write failed"));
                    }
                    let mut t = state.timer.lock().await;
                    t.last_on = Some(now);
                    drop(t);
                    println!("{} timer reconcile ON success", now.to_rfc3339());
                }
            } else if lamp_on {
                let ok = client.set_iot_value(&dev, "167", Value::from(0)).await?;
                if !ok {
                    let mut t = state.timer.lock().await;
                    t.startup_lamp_on = true;
                    drop(t);
                    return Err(anyhow!("OFF write failed"));
                }
                let mut t = state.timer.lock().await;
                t.last_off = Some(now);
                t.last_off_sent_date = Some(now.date_naive());
                t.startup_lamp_on = false;
                drop(t);
                println!("{} timer reconcile OFF success", now.to_rfc3339());
            }
            Ok(())
        }
        .await
    };
    match finish_session_op(&mut guard, result) {
        Ok(()) => {
            let mut t = state.timer.lock().await;
            record_timer_success(&mut t);
        }
        Err(e) => {
            let mut t = state.timer.lock().await;
            record_timer_failure(&mut t, Local::now());
            drop(t);
            println!("{} timer reconcile error: {}", now.to_rfc3339(), e);
        }
    }
}

async fn timer_tick(state: AppState) {
    let now = Local::now();
    let (
        enabled,
        on_time,
        off_time,
        reassert,
        last_on,
        last_off,
        last_off_date,
        startup_lamp_on,
        next_attempt,
    ) = {
        let t = state.timer.lock().await;
        (
            t.enabled,
            t.on_time,
            t.off_time,
            t.reassert_minutes,
            t.last_on.clone(),
            t.last_off.clone(),
            t.last_off_sent_date,
            t.startup_lamp_on,
            t.next_timer_attempt,
        )
    };
    if !enabled {
        return;
    }
    let action = decide_action(
        now,
        on_time,
        off_time,
        reassert.min(i64::MAX as u64) as i64,
        last_on,
        last_off,
        last_off_date,
        startup_lamp_on,
    );
    let Some(action) = action else {
        return;
    };
    if !timer_attempt_allowed(now, next_attempt) {
        debug_log("timer_backoff_active");
        return;
    }
    let on = action == TimerAction::On;
    match session_set_lamp(&state, on).await {
        Ok(()) => {
            let mut t = state.timer.lock().await;
            if on {
                t.last_on = Some(now);
            } else {
                t.last_off = Some(now);
                t.last_off_sent_date = Some(now.date_naive());
                t.startup_lamp_on = false;
            }
            record_timer_success(&mut t);
            drop(t);
            println!(
                "{} timer {} success",
                now.to_rfc3339(),
                if on { "ON" } else { "OFF" }
            );
        }
        Err(e) => {
            let mut t = state.timer.lock().await;
            record_timer_failure(&mut t, Local::now());
            drop(t);
            println!(
                "{} timer {} failed: {}",
                now.to_rfc3339(),
                if on { "ON" } else { "OFF" },
                e
            );
        }
    }
}

fn ensure_timer_worker(state: &AppState) {
    if claim_timer_worker(&state.timer_worker_running) {
        let st = state.clone();
        tokio::spawn(async move { timer_task(st).await; });
    } else {
        // Worker already exists: wake it so a pending activation reconciles promptly.
        state.timer_notify.notify_one();
    }
}

/// Single long-lived worker, spawned lazily on first enable. It runs the
/// activation reconcile only when `reconcile_pending` was set by startup or a
/// false->true enabled transition, then ticks every 30s while enabled. Disabled
/// ticks are gated, so nothing is written while disabled.
async fn timer_task(state: AppState) {
    loop {
        let run_reconcile = {
            let mut t = state.timer.lock().await;
            let enabled = t.enabled;
            take_reconcile_pending(enabled, &mut t.reconcile_pending)
        };
        if run_reconcile {
            startup_reconcile(state.clone()).await;
        }
        let notified = state.timer_notify.notified();
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                let enabled = state.timer.lock().await.enabled;
                if enabled {
                    timer_tick(state.clone()).await;
                }
            }
        }
    }
}

const INDEX_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>ieGeek Floodlight</title>
<link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'%3E%3Crect width='64' height='64' rx='14' fill='%230e1013'/%3E%3Ccircle cx='30' cy='32' r='9' fill='%23ffb454'/%3E%3Cpath d='M30 12v8M30 44v8M12 32h8M40 32h8M17 19l6 6M37 39l6 6M47 19l-6 6M23 39l-6 6' stroke='%23ffb454' stroke-width='4' stroke-linecap='round' fill='none'/%3E%3C/svg%3E">
<style>
  :root {
    color-scheme: dark;
    --bg: #0e1013;
    --card: #171a20;
    --border: #2a2f38;
    --text: #e8eaed;
    --muted: #9aa3af;
    --amber: #ffb454;
    --amber-soft: #ffd9a0;
    --amber-dim: #4a3416;
    --grey-dot: #767e8b;
    --focus: #7cc4ff;
    --alert: #ffc9c9;
    --green: #4ade80;
  }
  * { box-sizing: border-box; }
  body {
    font-family: system-ui, -apple-system, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
    background: var(--bg);
    color: var(--text);
    margin: 0;
    padding: 1.5rem 1rem 3rem;
  }
  .page { max-width: 980px; margin-inline: auto; }
  header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 1rem;
    margin-bottom: 1.25rem;
  }
  h1 { font-size: 1.4rem; font-weight: 650; margin: 0; }
  h2 { font-size: 1rem; font-weight: 600; margin: 0 0 0.75rem; }
  .card {
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 1.1rem 1.25rem;
    margin-bottom: 1rem;
  }

  .indicator {
    display: inline-flex;
    align-items: center;
    gap: 0.6rem;
    font-size: 1.3rem;
    font-weight: 650;
    padding: 0.6rem 1.1rem;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--card);
  }
  .indicator .dot {
    width: 16px;
    height: 16px;
    border-radius: 50%;
    flex: none;
    background: var(--grey-dot);
  }
  .indicator.on { color: var(--amber-soft); border-color: var(--amber); }
  .indicator.on .dot { background: var(--amber); box-shadow: 0 0 10px 2px rgba(255, 180, 84, 0.55); }
  .indicator.off { color: var(--muted); }
  .indicator.off .dot { background: var(--grey-dot); }
  .indicator.unknown { color: var(--muted); }
  .indicator.unknown .dot { background: transparent; border: 2px solid var(--muted); }
  .ind-wrap { display: flex; flex-direction: column; align-items: flex-end; gap: 0.35rem; }
  .ind-note { font-size: 0.82rem; color: var(--muted); }
  .ind-note[hidden] { display: none; }

  .controls { display: flex; flex-wrap: wrap; gap: 0.75rem; align-items: center; }
  button {
    font: inherit;
    min-height: 48px;
    padding: 0.6rem 1.4rem;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: #232833;
    color: var(--text);
    cursor: pointer;
    transition: background 0.15s ease, border-color 0.15s ease;
  }
  button:hover:not(:disabled) { background: #2c3342; }
  button:disabled { opacity: 0.55; cursor: progress; }
  button.active {
    background: var(--amber-dim);
    border-color: var(--amber);
    color: var(--amber-soft);
    font-weight: 650;
  }
  button.secondary { min-height: 40px; padding: 0.45rem 1rem; font-size: 0.9rem; color: var(--muted); }
  :focus-visible { outline: 2px solid var(--focus); outline-offset: 2px; }

  #msg { min-height: 1.3em; font-size: 0.95rem; color: var(--alert); margin-bottom: 1rem; }

  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(230px, 1fr));
    gap: 1rem;
    margin-bottom: 0.75rem;
  }
  .grid .card { margin-bottom: 0; }
  .label {
    display: block;
    font-size: 0.78rem;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--muted);
    margin-bottom: 0.45rem;
  }
  .value { font-size: 1.1rem; font-weight: 600; line-height: 1.45; overflow-wrap: anywhere; }
  .value.wrap { font-size: 0.95rem; font-weight: 500; }
  #updated { font-size: 0.85rem; color: var(--muted); margin: 0 0 1.25rem; }

  .timer-card .value { margin-bottom: 0.9rem; }
  .timer-row { display: flex; flex-wrap: wrap; gap: 0.6rem 0.75rem; align-items: center; }
  .timer-row > label { font-size: 0.9rem; color: var(--muted); }
  .check { display: inline-flex; align-items: center; gap: 0.45rem; }
  .check label { font-size: 0.95rem; color: var(--text); cursor: pointer; }
  input[type="time"] {
    font: inherit;
    color: var(--text);
    background: #0b0d10;
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 0.45rem 0.55rem;
    min-height: 44px;
  }
  input[type="checkbox"] { width: 1.15rem; height: 1.15rem; accent-color: var(--amber); cursor: pointer; }
  #btn-timer-save { min-height: 44px; }
  .help { font-size: 0.85rem; color: var(--muted); margin: 0.9rem 0 0; line-height: 1.5; max-width: 64ch; }
  .banner {
    background: #0b0d10;
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 0.85rem 1rem;
    margin-bottom: 0.9rem;
  }
  .state-pill {
    display: inline-block;
    font-size: 0.78rem;
    font-weight: 700;
    letter-spacing: 0.08em;
    padding: 0.25rem 0.65rem;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--card);
    color: var(--muted);
  }
  .state-pill.active { color: #aef0c2; border-color: var(--green); background: #14301f; }
  .state-pill.off, .state-pill.unknown { color: var(--muted); }
  .times { font-size: 1.3rem; font-weight: 650; margin-top: 0.55rem; line-height: 1.35; }
  .times.disabled { color: var(--muted); font-weight: 600; }
  .next { font-size: 0.85rem; color: var(--muted); margin-top: 0.35rem; }
  .next[hidden] { display: none; }

  .live-wrap {
    position: relative;
    width: 100%;
    aspect-ratio: 16 / 9;
    background: #000000;
    border-radius: 12px;
    overflow: hidden;
  }
  #live { display: block; width: 100%; height: 100%; object-fit: contain; background: #000000; }
  .warning {
    background: #3a2e14;
    border: 1px solid #7a5c1e;
    color: var(--amber-soft);
    border-radius: 10px;
    padding: 0.7rem 0.9rem;
    font-size: 0.9rem;
    margin-bottom: 0.75rem;
  }
  .warning[hidden] { display: none; }

  details {
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 0.9rem 1.1rem;
  }
  summary { cursor: pointer; font-weight: 600; }
  details pre {
    background: #0b0d10;
    color: #c9d1d9;
    padding: 0.8rem;
    border-radius: 8px;
    overflow-x: auto;
    font-size: 0.82rem;
    margin-bottom: 0;
  }

  @media (prefers-reduced-motion: reduce) {
    * { transition: none !important; animation: none !important; }
  }
</style>
</head>
<body>
<div class="page">
<header>
  <h1>ieGeek Floodlight</h1>
  <div class="ind-wrap">
    <div id="lamp-indicator" class="indicator unknown" role="status" aria-live="polite">
      <span class="dot" aria-hidden="true"></span>
      <span id="lamp-indicator-text">Lamp status unknown</span>
    </div>
    <div id="lamp-note" class="ind-note" role="status" aria-live="polite" hidden></div>
  </div>
</header>

<section class="card" aria-label="Lamp controls">
  <div class="controls">
    <button type="button" id="btn-on" onclick="lamp(true)">Lamp On</button>
    <button type="button" id="btn-off" onclick="lamp(false)">Lamp Off</button>
    <button type="button" id="btn-refresh" class="secondary" onclick="refresh()">Refresh</button>
  </div>
</section>

<div id="msg" role="status" aria-live="polite"></div>

<section aria-label="Status summary">
  <div class="grid">
    <div class="card"><span class="label">Brightness</span><span class="value" id="brightness">&mdash;</span></div>
    <div class="card"><span class="label">Schedule</span><span class="value" id="schedule">&mdash;</span></div>
  </div>
  <p id="updated"></p>
</section>

<section class="card timer-card" aria-label="Light schedule settings">
  <span class="label">Light schedule (this app)</span>
  <div class="banner">
    <span id="schedule-state" class="state-pill unknown" role="status" aria-live="polite">SCHEDULE —</span>
    <div id="schedule-times" class="times disabled">—</div>
    <div id="schedule-next" class="next" hidden></div>
  </div>
  <div class="value wrap" id="timer-summary">&mdash;</div>
  <div class="timer-row">
    <span class="check">
      <input type="checkbox" id="timer-enabled">
      <label for="timer-enabled">Enable timer</label>
    </span>
    <label for="timer-on">On</label>
    <input type="time" id="timer-on">
    <label for="timer-off">Off</label>
    <input type="time" id="timer-off">
    <button type="button" id="btn-timer-save" onclick="saveTimer()">Save schedule</button>
  </div>
  <p class="help">When enabled, the lamp may turn on or off immediately to match this schedule. The camera's own schedule is disabled and is not controlled here.</p>
</section>

<section class="card" aria-label="Live view">
  <h2>Live view</h2>
  <div id="stream-note" class="warning" hidden></div>
  <div class="live-wrap">
    <img id="live" src="/stream.mjpeg" alt="Live camera stream">
  </div>
</section>

<details>
  <summary>Technical details</summary>
  <pre id="status">loading...</pre>
</details>
</div>
<script>
const msgEl = document.getElementById('msg');
const imgEl = document.getElementById('live');
const noteEl = document.getElementById('stream-note');
const indEl = document.getElementById('lamp-indicator');
const indTxt = document.getElementById('lamp-indicator-text');
const noteInd = document.getElementById('lamp-note');
const btnOn = document.getElementById('btn-on');
const btnOff = document.getElementById('btn-off');
const timerEnabled = document.getElementById('timer-enabled');
const timerOn = document.getElementById('timer-on');
const timerOff = document.getElementById('timer-off');
const btnSave = document.getElementById('btn-timer-save');
let timerDirty = false;
[timerEnabled, timerOn, timerOff].forEach(function(el){
  el.addEventListener('input', function(){ timerDirty = true; });
  el.addEventListener('change', function(){ timerDirty = true; });
});
let rtspConfigured = true;
let streamFailed = false;
function setMsg(s){ msgEl.textContent = s; }
function showNote(s){ noteEl.textContent = s; noteEl.hidden = false; }
imgEl.addEventListener('error', function(){
  streamFailed = true;
  if(rtspConfigured === false){
    showNote('Live view is not configured: set RTSP_PASSWORD in the env file to enable the camera stream.');
  } else {
    showNote('Live stream failed to load. Check RTSP_PASSWORD and camera connectivity.');
  }
});
function updateStreamNote(){
  if(rtspConfigured === false){
    showNote('Live view is not configured: set RTSP_PASSWORD in the env file to enable the camera stream.');
  } else if(!streamFailed){
    noteEl.hidden = true;
  }
}
function fmtTime12(hhmm){
  const raw = (hhmm == null) ? '' : String(hhmm);
  const p = raw.split(':');
  const h = parseInt(p[0], 10);
  if(isNaN(h) || h < 0 || h > 23){ return raw; }
  const m = (p.length > 1 && p[1] !== '') ? p[1] : '00';
  const ap = h < 12 ? 'AM' : 'PM';
  const h12 = (h % 12) === 0 ? 12 : (h % 12);
  return h12 + ':' + m + ' ' + ap;
}
function fmtStamp(s){
  if(!s){ return 'never'; }
  const d = new Date(s);
  if(isNaN(d.getTime())){ return String(s); }
  return d.toLocaleString();
}
function renderLamp(on, cam){
  indEl.classList.remove('on', 'off', 'unknown');
  if(on === null){
    indEl.classList.add('unknown');
    indTxt.textContent = 'Lamp status unknown';
  } else if(on){
    indEl.classList.add('on');
    indTxt.textContent = 'Lamp ON';
  } else {
    indEl.classList.add('off');
    indTxt.textContent = 'Lamp OFF';
  }
  let note = '';
  if(on !== null && cam !== null && on !== cam){
    note = 'Camera reports lamp ' + (cam ? 'on' : 'off');
  }
  noteInd.textContent = note;
  noteInd.hidden = (note === '');
  btnOn.classList.toggle('active', on === true);
  btnOff.classList.toggle('active', on === false);
}
function renderBrightness(b){
  document.getElementById('brightness').textContent =
    (b == null || b === '') ? '—' : String(b) + ' %';
}
function renderSchedule(sc){
  const el = document.getElementById('schedule');
  if(!sc || !sc.enable){ el.textContent = 'Disabled'; return; }
  el.textContent = 'Enabled · ' + fmtTime12(sc.from) + ' – ' + fmtTime12(sc.to);
}
function parseHHMM(s){
  if(!s){ return null; }
  const p = String(s).split(':');
  const h = parseInt(p[0], 10);
  const m = parseInt(p[1], 10);
  if(isNaN(h) || isNaN(m) || h < 0 || h > 23 || m < 0 || m > 59){ return null; }
  return h * 60 + m;
}
function humanizeMins(mins){
  let m = Math.floor(mins);
  if(m < 1){ m = 1; }
  if(m < 60){ return m + 'm'; }
  const h = Math.floor(m / 60);
  const r = m % 60;
  return r ? (h + 'h ' + r + 'm') : (h + 'h');
}
function nextChangeText(t){
  const onMin = parseHHMM(t.on_time);
  const offMin = parseHHMM(t.off_time);
  if(onMin === null || offMin === null){ return ''; }
  const now = new Date();
  const nowMin = now.getHours() * 60 + now.getMinutes() + now.getSeconds() / 60;
  function until(target){
    let d = target - nowMin;
    if(d <= 0){ d += 1440; }
    return d;
  }
  const onIn = until(onMin);
  const offIn = until(offMin);
  if(onIn <= offIn){
    return 'Next: turns ON at ' + fmtTime12(t.on_time) + ' (in ' + humanizeMins(onIn) + ')';
  }
  return 'Next: turns OFF at ' + fmtTime12(t.off_time) + ' (in ' + humanizeMins(offIn) + ')';
}
function renderScheduleBanner(t){
  const pill = document.getElementById('schedule-state');
  const times = document.getElementById('schedule-times');
  const next = document.getElementById('schedule-next');
  pill.classList.remove('active', 'off', 'unknown');
  if(!t || parseHHMM(t.on_time) === null || parseHHMM(t.off_time) === null){
    pill.classList.add('unknown');
    pill.textContent = 'SCHEDULE —';
    times.textContent = '—';
    times.classList.add('disabled');
    next.textContent = '';
    next.hidden = true;
    return;
  }
  times.textContent = fmtTime12(t.on_time) + ' → ' + fmtTime12(t.off_time);
  if(t.enabled){
    pill.classList.add('active');
    pill.textContent = 'SCHEDULE ACTIVE';
    times.classList.remove('disabled');
    const nx = nextChangeText(t);
    next.textContent = nx;
    next.hidden = (nx === '');
  } else {
    pill.classList.add('off');
    pill.textContent = 'SCHEDULE OFF';
    times.classList.add('disabled');
    next.textContent = '';
    next.hidden = true;
  }
}
function renderTimer(t){
  const el = document.getElementById('timer-summary');
  if(!t || !t.enabled){
    el.textContent = 'Off';
  } else {
    el.textContent = 'On · on ' + fmtTime12(t.on_time) + ', off ' + fmtTime12(t.off_time) +
      ' · last on ' + fmtStamp(t.last_on_rfc3339) +
      ' · last off ' + fmtStamp(t.last_off_rfc3339);
  }
  renderScheduleBanner(t);
  if(timerDirty){ return; }
  timerEnabled.checked = !!(t && t.enabled);
  timerOn.value = (t && t.on_time) ? String(t.on_time) : '';
  timerOff.value = (t && t.off_time) ? String(t.off_time) : '';
}
function renderUpdated(){
  const d = new Date();
  const p = function(n){ return String(n).padStart(2, '0'); };
  document.getElementById('updated').textContent =
    'Updated ' + p(d.getHours()) + ':' + p(d.getMinutes()) + ':' + p(d.getSeconds());
}
function setBusy(b){
  btnOn.disabled = b;
  btnOff.disabled = b;
  btnOn.setAttribute('aria-busy', b ? 'true' : 'false');
  btnOff.setAttribute('aria-busy', b ? 'true' : 'false');
}
function lampStatusOf(v){
  if(v === 1 || v === '1' || v === true){ return true; }
  if(v === 0 || v === '0' || v === false){ return false; }
  return null;
}
async function refresh(){
  try {
    const r = await fetch('/api/status', {cache:'no-store'});
    const j = await r.json().catch(() => ({}));
    if(!r.ok){ renderLamp(null, null); setMsg(j.error || ('status error ' + r.status)); return; }
    document.getElementById('status').textContent = JSON.stringify(j, null, 2);
    renderLamp(lampStatusOf(j.manual_lamp), lampStatusOf(j.lamp_status));
    renderBrightness(j.brightness);
    renderSchedule(j.schedule);
    renderTimer(j.timer);
    renderUpdated();
    rtspConfigured = j.rtsp_configured !== false;
    updateStreamNote();
    setMsg('');
  } catch(e) { renderLamp(null, null); setMsg('status request failed'); }
}
async function post(path, body){
  setBusy(true);
  setMsg('working...');
  try {
    const opts = {method:'POST', headers:{}};
    if(body !== null){ opts.headers['Content-Type'] = 'application/json'; opts.body = JSON.stringify(body); }
    const r = await fetch(path, opts);
    const j = await r.json().catch(() => ({}));
    if(!r.ok){ setMsg(j.error || ('request failed ' + r.status)); }
  } catch(e) { setMsg('request failed'); }
  await refresh();
  setBusy(false);
}
function lamp(on){ post('/api/lamp', {on: on}); }
async function saveTimer(){
  const onTime = timerOn.value;
  const offTime = timerOff.value;
  if(!onTime || !offTime){ setMsg('Set both on and off times'); return; }
  if(onTime === offTime){ setMsg('On and off times must differ'); return; }
  btnSave.disabled = true;
  btnSave.setAttribute('aria-busy', 'true');
  setMsg('working...');
  try {
    const r = await fetch('/api/timer', {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({enabled: !!timerEnabled.checked, on_time: onTime, off_time: offTime})
    });
    const j = await r.json().catch(() => ({}));
    if(!r.ok){
      setMsg(j.error || 'save failed');
    } else {
      timerDirty = false;
      await refresh();
      setMsg('Schedule saved');
    }
  } catch(e) { setMsg('save failed'); }
  btnSave.disabled = false;
  btnSave.setAttribute('aria-busy', 'false');
}
refresh();
</script>
</body>
</html>
"#;

async fn serve(creds: Creds, video: VideoConfig, timer_config: PathBuf) -> Result<()> {
    let port: u16 = match std::env::var("GUI_PORT") {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<u16>()
            .map_err(|_| anyhow!("invalid GUI_PORT"))?,
        _ => 8787,
    };
    let timer = load_initial_timer_state(&timer_config);
    let initial_enabled = timer.enabled;
    let state = AppState {
        creds: Arc::new(creds),
        video: Arc::new(video),
        timer: Arc::new(Mutex::new(timer)),
        timer_config: Arc::new(timer_config),
        timer_worker_running: Arc::new(AtomicBool::new(false)),
        timer_notify: Arc::new(Notify::new()),
        session: Arc::new(Mutex::new(SessionState {
            client: None,
            gate: LoginGate::default(),
        })),
        camera_ip: Arc::new(Mutex::new(None)),
    };
    let app = Router::new()
        .route("/", get(index))
        .route("/api/status", get(api_status))
        .route("/api/timer", post(api_timer))
        .route("/api/lamp", post(api_lamp))
        .route("/api/schedule-toggle", post(api_schedule_toggle))
        .route("/stream.mjpeg", get(stream_mjpeg))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|_| anyhow!("cannot bind 127.0.0.1:{}", port))?;
    if initial_enabled {
        // Started enabled: one activation reconcile, then 30s ticks.
        ensure_timer_worker(&state);
    }
    println!("listening on 127.0.0.1:{}", port);
    axum::serve(listener, app)
        .await
        .map_err(|_| anyhow!("server error"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

async fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut mode = "status".to_string();
    let mut mode_set = false;
    let mut env_path = "/tmp/opencode/ha-clouedge-meari/.env".to_string();
    while let Some(arg) = args.next() {
        if arg == "--env" {
            let v = args.next().ok_or_else(|| anyhow!("--env requires a path"))?;
            env_path = v;
        } else if let Some(v) = arg.strip_prefix("--env=") {
            env_path = v.to_string();
        } else if (arg == "status" || arg == "serve") && !mode_set {
            mode = arg;
            mode_set = true;
        } else {
            return Err(anyhow!(
                "usage: iegeek-light-gui [status|serve] [--env PATH]"
            ));
        }
    }
    let env_path = PathBuf::from(&env_path);
    let (creds, video) = load_config(&env_path)?;
    match mode.as_str() {
        "serve" => {
            let timer_config_env = std::env::var("TIMER_CONFIG").ok();
            let timer_config =
                resolve_timer_config_path(&env_path, timer_config_env.as_deref());
            serve(creds, video, timer_config).await
        }
        _ => {
            let summary = fetch_status(&creds, video.rtsp_configured()).await?;
            let out = serde_json::to_string_pretty(&summary)
                .map_err(|_| anyhow!("JSON encode failed"))?;
            println!("{}", out);
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {}", e);
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn local_dt(h: u32, m: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 25, h, m, 0)
            .earliest()
            .unwrap()
    }

    // Overnight window 17:00 -> 07:00, reassert 20 minutes.

    #[test]
    fn at_1659_no_action() {
        let now = local_dt(16, 59);
        assert!(!in_window(now.time(), hm(17, 0), hm(7, 0)));
        assert_eq!(
            decide_action(now, hm(17, 0), hm(7, 0), 20, None, None, None, false),
            None
        );
    }

    #[test]
    fn at_1700_on_due() {
        let now = local_dt(17, 0);
        assert!(in_window(now.time(), hm(17, 0), hm(7, 0)));
        assert_eq!(
            decide_action(now, hm(17, 0), hm(7, 0), 20, None, None, None, false),
            Some(TimerAction::On)
        );
    }

    #[test]
    fn at_2000_reassert_only_after_20_minutes() {
        let now = local_dt(20, 0);
        let recent = local_dt(19, 45); // 15 min ago
        let boundary = local_dt(19, 40); // exactly 20 min ago
        let stale = local_dt(19, 39); // 21 min ago
        assert_eq!(
            decide_action(
                now,
                hm(17, 0),
                hm(7, 0),
                20,
                Some(recent),
                None,
                None,
                false
            ),
            None
        );
        assert_eq!(
            decide_action(
                now,
                hm(17, 0),
                hm(7, 0),
                20,
                Some(boundary),
                None,
                None,
                false
            ),
            Some(TimerAction::On)
        );
        assert_eq!(
            decide_action(
                now,
                hm(17, 0),
                hm(7, 0),
                20,
                Some(stale),
                None,
                None,
                false
            ),
            Some(TimerAction::On)
        );
        assert_eq!(
            decide_action(now, hm(17, 0), hm(7, 0), 20, None, None, None, false),
            Some(TimerAction::On)
        );
    }

    #[test]
    fn at_0659_still_in_window_no_action() {
        let now = local_dt(6, 59);
        assert!(in_window(now.time(), hm(17, 0), hm(7, 0)));
        let last_on = local_dt(6, 45);
        assert_eq!(
            decide_action(
                now,
                hm(17, 0),
                hm(7, 0),
                20,
                Some(last_on),
                None,
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn at_0700_off_due_once() {
        let now = local_dt(7, 0);
        let on = hm(17, 0);
        let off = hm(7, 0);
        assert!(!in_window(now.time(), on, off));
        let last_on = local_dt(6, 40);
        assert_eq!(
            decide_action(now, on, off, 20, Some(last_on), None, None, false),
            Some(TimerAction::Off)
        );
        // Already sent OFF today -> no repeat.
        assert_eq!(
            decide_action(
                now,
                on,
                off,
                20,
                Some(last_on),
                Some(now),
                Some(now.date_naive()),
                false
            ),
            None
        );
    }

    #[test]
    fn at_1200_no_action() {
        let now = local_dt(12, 0);
        let on = hm(17, 0);
        let off = hm(7, 0);
        assert!(!in_window(now.time(), on, off));
        // Fresh state: no evidence the lamp was turned on -> nothing.
        assert_eq!(
            decide_action(now, on, off, 20, None, None, None, false),
            None
        );
        // Normal day: ON early morning, OFF at 07:00, quiet at noon.
        let last_on = local_dt(6, 40);
        let last_off = local_dt(7, 0);
        assert_eq!(
            decide_action(
                now,
                on,
                off,
                20,
                Some(last_on),
                Some(last_off),
                Some(now.date_naive()),
                false
            ),
            None
        );
    }

    #[test]
    fn startup_reconcile_found_lamp_on_leads_to_off() {
        let now = local_dt(12, 0);
        assert_eq!(
            decide_action(
                now,
                hm(17, 0),
                hm(7, 0),
                20,
                None,
                None,
                None,
                true
            ),
            Some(TimerAction::Off)
        );
    }

    #[test]
    fn same_day_window() {
        let on = hm(9, 0);
        let off = hm(17, 0);
        assert!(!in_window(hm(8, 59), on, off));
        assert!(in_window(hm(9, 0), on, off));
        assert!(in_window(hm(16, 59), on, off));
        assert!(!in_window(hm(17, 0), on, off));

        // Before ON time nothing is due.
        assert_eq!(
            decide_action(local_dt(8, 59), on, off, 20, None, None, None, false),
            None
        );
        // At ON time ON is due.
        assert_eq!(
            decide_action(local_dt(9, 0), on, off, 20, None, None, None, false),
            Some(TimerAction::On)
        );
        // Midday: reassert respects the interval.
        assert_eq!(
            decide_action(
                local_dt(12, 0),
                on,
                off,
                20,
                Some(local_dt(11, 50)),
                None,
                None,
                false
            ),
            None
        );
        assert_eq!(
            decide_action(
                local_dt(12, 0),
                on,
                off,
                20,
                Some(local_dt(11, 40)),
                None,
                None,
                false
            ),
            Some(TimerAction::On)
        );
        // At OFF time OFF is due once after an ON in this window.
        let last_on = local_dt(9, 0);
        let evening = local_dt(17, 0);
        assert_eq!(
            decide_action(evening, on, off, 20, Some(last_on), None, None, false),
            Some(TimerAction::Off)
        );
        assert_eq!(
            decide_action(
                evening,
                on,
                off,
                20,
                Some(last_on),
                Some(evening),
                Some(evening.date_naive()),
                false
            ),
            None
        );
        // Before OFF time, an earlier last_on must not trigger OFF.
        assert_eq!(
            decide_action(
                local_dt(16, 59),
                on,
                off,
                20,
                Some(local_dt(16, 45)),
                None,
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn helpers_parse_time_and_format_sn() {
        assert_eq!(parse_hhmm("17:00"), Some(hm(17, 0)));
        assert_eq!(parse_hhmm("7:05"), Some(hm(7, 5)));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(format_sn("123456789"), "0000000123456789");
        assert_eq!(format_sn("ABCD1234"), "1234");
        assert_eq!(format_sn(""), "");
    }

    #[test]
    fn crypto_roundtrips() {
        let enc = aes_encrypt("user@example.invalid", "0123456789abcdef").unwrap();
        let dec = aes_decrypt(&enc, "0123456789abcdef").unwrap();
        assert_eq!(dec, "user@example.invalid");
        let d = des_encrypt("secret").unwrap();
        assert!(!d.is_empty());
    }

    fn video_with(password: Option<&str>, fallback: Option<&str>) -> VideoConfig {
        VideoConfig {
            rtsp_url: None,
            rtsp_username: "admin".to_string(),
            rtsp_password: password.map(|s| s.to_string()),
            camera_ip_fallback: fallback.map(|s| s.to_string()),
            ffmpeg: "/usr/bin/ffmpeg".to_string(),
        }
    }

    #[test]
    fn rtsp_url_resolution_and_encoding() {
        assert_eq!(percent_encode_userinfo("p@ss:w/rd?#%"), "p%40ss%3Aw%2Frd%3F%23%25");
        let video = video_with(Some("p@ss:w/rd?#%"), Some("10.0.0.2"));
        assert!(video.rtsp_configured());
        assert_eq!(
            build_rtsp_url(&video, Some("192.168.1.50")).unwrap(),
            "rtsp://admin:p%40ss%3Aw%2Frd%3F%23%25@192.168.1.50:8554/Streaming/Channels/101"
        );
        // CAMERA_IP fallback when code 126 is not available.
        assert_eq!(
            build_rtsp_url(&video, None).unwrap(),
            "rtsp://admin:p%40ss%3Aw%2Frd%3F%23%25@10.0.0.2:8554/Streaming/Channels/101"
        );
        // RTSP_URL wins over everything.
        let mut override_video = video.clone();
        override_video.rtsp_url = Some("rtsp://u:p@host:8554/custom".to_string());
        assert_eq!(
            build_rtsp_url(&override_video, Some("1.2.3.4")).unwrap(),
            "rtsp://u:p@host:8554/custom"
        );
        // No RTSP_URL and no RTSP_PASSWORD -> explicit error.
        let no_pw = video_with(None, None);
        assert!(!no_pw.rtsp_configured());
        assert_eq!(
            build_rtsp_url(&no_pw, Some("1.2.3.4")),
            Err("RTSP_PASSWORD not set".to_string())
        );
        // Password present but no camera IP anywhere.
        let no_ip = video_with(Some("secret"), None);
        assert!(no_ip.rtsp_configured());
        assert_eq!(
            build_rtsp_url(&no_ip, None),
            Err("camera IP unavailable".to_string())
        );
        // RTSP_URL alone counts as configured even without a password.
        let mut url_only = video_with(None, None);
        url_only.rtsp_url = Some("rtsp://host/stream".to_string());
        assert!(url_only.rtsp_configured());
        assert_eq!(
            build_rtsp_url(&url_only, None).unwrap(),
            "rtsp://host/stream"
        );
    }

    #[test]
    fn form_encoding_matches_www_form() {
        let mut p = BTreeMap::new();
        p.insert("a b".to_string(), "x+y&z=1".to_string());
        assert_eq!(form_encode(&p), "a+b=x%2By%26z%3D1");
        p.clear();
        p.insert("equipmentNo".to_string(), " ".to_string());
        assert_eq!(form_encode(&p), "equipmentNo=+");
    }

    fn test_settings(
        enabled: bool,
        on: (u32, u32),
        off: (u32, u32),
        reassert: u64,
    ) -> TimerSettings {
        TimerSettings {
            enabled,
            on_time: hm(on.0, on.1),
            off_time: hm(off.0, off.1),
            reassert_minutes: reassert,
        }
    }

    fn test_timer_state() -> TimerState {
        TimerState {
            enabled: false,
            on_time: hm(17, 0),
            off_time: hm(7, 0),
            reassert_minutes: 20,
            last_on: Some(local_dt(17, 0)),
            last_off: Some(local_dt(7, 0)),
            last_off_sent_date: NaiveDate::from_ymd_opt(2026, 12, 25),
            startup_lamp_on: true,
            reconcile_pending: false,
            consecutive_timer_failures: 2,
            next_timer_attempt: Some(local_dt(21, 0)),
        }
    }

    #[test]
    fn timer_update_validation_accepts_and_rejects() {
        let ok = validate_timer_fields(false, "18:30", "06:15", Some(15)).unwrap();
        assert!(!ok.enabled);
        assert_eq!(ok.on_time, hm(18, 30));
        assert_eq!(ok.off_time, hm(6, 15));
        assert_eq!(ok.reassert_minutes, Some(15));

        // Absent reassert_minutes stays None (caller keeps current).
        let keep = validate_timer_fields(true, "17:00", "07:00", None).unwrap();
        assert!(keep.enabled);
        assert_eq!(keep.reassert_minutes, None);

        // Reassert bounds: 1 and 1440 accepted; 0 and 1441 rejected.
        assert!(validate_timer_fields(false, "17:00", "07:00", Some(1)).is_some());
        assert!(validate_timer_fields(false, "17:00", "07:00", Some(1440)).is_some());
        assert!(validate_timer_fields(false, "17:00", "07:00", Some(0)).is_none());
        assert!(validate_timer_fields(false, "17:00", "07:00", Some(1441)).is_none());

        // Equal on/off = empty window -> reject.
        assert!(validate_timer_fields(false, "07:00", "07:00", None).is_none());
        assert!(validate_timer_fields(true, "23:59", "23:59", Some(20)).is_none());

        // Invalid HH:MM on either side -> reject.
        for bad in ["", "25:00", "12:60", "abc", "17", "17:00:00", "-1:00"] {
            assert!(
                validate_timer_fields(false, bad, "07:00", None).is_none(),
                "bad on_time {bad}"
            );
            assert!(
                validate_timer_fields(false, "17:00", bad, None).is_none(),
                "bad off_time {bad}"
            );
        }
    }

    #[test]
    fn timer_update_serde_requires_fields_and_types() {
        assert!(serde_json::from_str::<TimerUpdateRequest>(
            r#"{"on_time":"17:00","off_time":"07:00"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<TimerUpdateRequest>(
            r#"{"enabled":false,"off_time":"07:00"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<TimerUpdateRequest>(
            r#"{"enabled":false,"on_time":"17:00"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<TimerUpdateRequest>(
            r#"{"enabled":"no","on_time":"17:00","off_time":"07:00"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<TimerUpdateRequest>(
            r#"{"enabled":false,"on_time":"17:00","off_time":"07:00","reassert_minutes":"15"}"#
        )
        .is_err());
        let ok: TimerUpdateRequest = serde_json::from_str(
            r#"{"enabled":false,"on_time":"17:00","off_time":"07:00"}"#,
        )
        .unwrap();
        assert!(!ok.enabled);
        assert_eq!(ok.reassert_minutes, None);
        let ok2: TimerUpdateRequest = serde_json::from_str(
            r#"{"enabled":true,"on_time":"17:00","off_time":"07:00","reassert_minutes":15}"#,
        )
        .unwrap();
        assert!(ok2.enabled);
        assert_eq!(ok2.reassert_minutes, Some(15));
    }

    #[test]
    fn timer_update_preserves_runtime_state_and_transitions() {
        let mut st = test_timer_state();
        let last_on = st.last_on.clone();
        let last_off = st.last_off.clone();
        let last_off_date = st.last_off_sent_date;
        let timer_failures = st.consecutive_timer_failures;
        let next_timer_attempt = st.next_timer_attempt;

        // Disabled -> enabled: queues reconcile, absent reassert keeps 20.
        let on_enable = validate_timer_fields(true, "18:30", "06:15", None).unwrap();
        assert!(apply_valid_timer_update(&mut st, &on_enable));
        assert!(st.enabled);
        assert_eq!(st.on_time, hm(18, 30));
        assert_eq!(st.off_time, hm(6, 15));
        assert_eq!(st.reassert_minutes, 20);
        assert!(st.reconcile_pending);
        assert_eq!(st.last_on, last_on);
        assert_eq!(st.last_off, last_off);
        assert_eq!(st.last_off_sent_date, last_off_date);
        assert!(st.startup_lamp_on);
        assert_eq!(st.consecutive_timer_failures, timer_failures);
        assert_eq!(st.next_timer_attempt, next_timer_attempt);

        // Worker consumes pending; repeated save while enabled does not re-queue.
        assert!(take_reconcile_pending(true, &mut st.reconcile_pending));
        assert!(!st.reconcile_pending);
        let repeat = validate_timer_fields(true, "19:00", "06:30", Some(30)).unwrap();
        assert!(!apply_valid_timer_update(&mut st, &repeat));
        assert!(!st.reconcile_pending);
        assert_eq!(st.on_time, hm(19, 0));
        assert_eq!(st.off_time, hm(6, 30));
        assert_eq!(st.reassert_minutes, 30);
        assert_eq!(st.last_on, last_on);
        assert_eq!(st.last_off, last_off);
        assert_eq!(st.last_off_sent_date, last_off_date);
        assert!(st.startup_lamp_on);
        assert_eq!(st.consecutive_timer_failures, timer_failures);
        assert_eq!(st.next_timer_attempt, next_timer_attempt);

        // Disabling clears any pending reconcile but keeps runtime backoff fields.
        st.reconcile_pending = true;
        let disable = validate_timer_fields(false, "19:00", "06:30", None).unwrap();
        assert!(!apply_valid_timer_update(&mut st, &disable));
        assert!(!st.enabled);
        assert!(!st.reconcile_pending);
        assert_eq!(st.reassert_minutes, 30);
        assert_eq!(st.last_on, last_on);
        assert_eq!(st.last_off, last_off);
        assert_eq!(st.last_off_sent_date, last_off_date);
        assert!(st.startup_lamp_on);
        assert_eq!(st.consecutive_timer_failures, timer_failures);
        assert_eq!(st.next_timer_attempt, next_timer_attempt);
    }

    #[test]
    fn timer_config_roundtrip_and_precedence() {
        let saved = test_settings(false, (18, 30), (6, 15), 15);
        let text = serialize_timer_config(&saved);
        assert_eq!(
            text,
            "TIMER_ENABLED=0\nON_TIME=18:30\nOFF_TIME=06:15\nREASSERT_MINUTES=15\n"
        );
        // File overrides every key from the env-derived base.
        let base = test_settings(true, (17, 0), (7, 0), 20);
        let (merged, invalid) = merge_timer_settings(base.clone(), &text);
        assert!(invalid.is_empty());
        assert_eq!(merged, saved);
        // Round-trip in the other direction (disabled base -> enabled file).
        let enabled_text = serialize_timer_config(&base);
        let (merged2, invalid2) = merge_timer_settings(saved.clone(), &enabled_text);
        assert!(invalid2.is_empty());
        assert_eq!(merged2, base);

        // Partial override keeps other base keys; comments/unknown keys ignored.
        let (partial, inv) = merge_timer_settings(
            base.clone(),
            "# timer\n\nOFF_TIME=06:45\nUNKNOWN_KEY=whatever\n",
        );
        assert!(inv.is_empty());
        assert_eq!(partial, test_settings(true, (17, 0), (6, 45), 20));

        // Invalid known values are ignored per-key; valid keys still apply.
        let bad_values =
            "TIMER_ENABLED=yes\nON_TIME=25:00\nOFF_TIME=06:15\nREASSERT_MINUTES=0\nnot-a-kv\n";
        let (m2, inv2) = merge_timer_settings(base.clone(), bad_values);
        assert_eq!(m2, test_settings(true, (17, 0), (6, 15), 20));
        assert_eq!(
            inv2,
            vec!["TIMER_ENABLED", "ON_TIME", "REASSERT_MINUTES", "line"]
        );

        let (m3, inv3) = merge_timer_settings(
            base.clone(),
            "TIMER_ENABLED=0\nREASSERT_MINUTES=1441\nON_TIME=bad\nOFF_TIME=6:05\n",
        );
        assert_eq!(m3, test_settings(false, (17, 0), (6, 5), 20));
        assert_eq!(inv3, vec!["REASSERT_MINUTES", "ON_TIME"]);
    }

    #[test]
    fn timer_config_path_resolution() {
        assert_eq!(
            resolve_timer_config_path(Path::new("/tmp/opencode/demo/.env"), None),
            PathBuf::from("/tmp/opencode/demo/timer.conf")
        );
        assert_eq!(
            resolve_timer_config_path(Path::new("conf/.env"), None),
            PathBuf::from("conf/timer.conf")
        );
        assert_eq!(
            resolve_timer_config_path(Path::new("/a/.env"), Some("/x/custom.conf")),
            PathBuf::from("/x/custom.conf")
        );
        assert_eq!(
            resolve_timer_config_path(Path::new("/a/.env"), Some("   ")),
            PathBuf::from("/a/timer.conf")
        );
    }

    #[test]
    fn timer_worker_claim_is_exclusive() {
        let flag = AtomicBool::new(false);
        assert!(claim_timer_worker(&flag));
        assert!(!claim_timer_worker(&flag));
        assert!(flag.load(Ordering::Acquire));

        let shared = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let f = shared.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                claim_timer_worker(&f)
            }));
        }
        let mut winners = 0;
        for h in handles {
            if h.join().unwrap() {
                winners += 1;
            }
        }
        assert_eq!(winners, 1);
        assert!(shared.load(Ordering::Acquire));
    }

    #[test]
    fn reconcile_pending_gate_allows_one_reconcile_per_activation() {
        let mut pending = true;
        assert!(take_reconcile_pending(true, &mut pending));
        assert!(!pending);
        // Repeated saves while enabled must not reconcile again.
        assert!(!take_reconcile_pending(true, &mut pending));

        // While disabled the gate clears pending and never reconciles.
        pending = true;
        assert!(!take_reconcile_pending(false, &mut pending));
        assert!(!pending);
        assert!(!take_reconcile_pending(false, &mut pending));
        assert!(!pending);
    }

    #[test]
    fn backoff_delay_sequence_and_cap() {
        assert_eq!(backoff_delay_minutes(0), 0);
        assert_eq!(backoff_delay_minutes(1), 5);
        assert_eq!(backoff_delay_minutes(2), 10);
        assert_eq!(backoff_delay_minutes(3), 20);
        assert_eq!(backoff_delay_minutes(4), 40);
        assert_eq!(backoff_delay_minutes(5), 60);
        assert_eq!(backoff_delay_minutes(6), 60);
        assert_eq!(backoff_delay_minutes(100), 60);
    }

    #[test]
    fn login_gate_backoff_refuses_then_allows_and_resets() {
        let t0 = local_dt(12, 0);
        let mut gate = LoginGate::default();
        assert!(gate.login_allowed(t0));

        // First failure: 5 minutes.
        gate.record_login_failure(t0);
        assert_eq!(gate.consecutive_failures, 1);
        assert_eq!(
            gate.next_login_not_before,
            Some(t0 + chrono::Duration::minutes(5))
        );
        // Refused before allowed time, allowed at/after it.
        assert!(!gate.login_allowed(t0 + chrono::Duration::minutes(4)));
        assert!(!gate.login_allowed(
            t0 + chrono::Duration::minutes(5) - chrono::Duration::seconds(1)
        ));
        assert!(gate.login_allowed(t0 + chrono::Duration::minutes(5)));
        assert!(gate.login_allowed(t0 + chrono::Duration::minutes(6)));

        // Consecutive failures escalate 10, 20, 40, 60, 60 (cap).
        for expected in [10, 20, 40, 60, 60] {
            gate.record_login_failure(t0);
            let delay = backoff_delay_minutes(gate.consecutive_failures);
            assert_eq!(delay, expected);
            assert_eq!(
                gate.next_login_not_before,
                Some(t0 + chrono::Duration::minutes(expected))
            );
        }
        assert!(!gate.login_allowed(t0 + chrono::Duration::minutes(59)));

        // Success resets count and gate; next failure restarts at 5m.
        gate.record_login_success();
        assert_eq!(gate.consecutive_failures, 0);
        assert_eq!(gate.next_login_not_before, None);
        assert!(gate.login_allowed(t0));
        gate.record_login_failure(t0);
        assert_eq!(gate.consecutive_failures, 1);
        assert_eq!(
            gate.next_login_not_before,
            Some(t0 + chrono::Duration::minutes(5))
        );
    }

    #[test]
    fn timer_gate_skips_before_attempt_records_failures_and_clears() {
        let t0 = local_dt(12, 0);
        let mut st = test_timer_state();
        st.consecutive_timer_failures = 0;
        st.next_timer_attempt = None;
        assert!(timer_attempt_allowed(t0, st.next_timer_attempt));

        // Failure 1 -> gate 5 minutes.
        record_timer_failure(&mut st, t0);
        assert_eq!(st.consecutive_timer_failures, 1);
        assert_eq!(
            st.next_timer_attempt,
            Some(t0 + chrono::Duration::minutes(5))
        );
        assert!(!timer_attempt_allowed(
            t0 + chrono::Duration::minutes(4),
            st.next_timer_attempt
        ));
        assert!(!timer_attempt_allowed(
            t0 + chrono::Duration::minutes(5) - chrono::Duration::seconds(1),
            st.next_timer_attempt
        ));
        assert!(timer_attempt_allowed(
            t0 + chrono::Duration::minutes(5),
            st.next_timer_attempt
        ));

        // Escalation: 10, 20, 40, 60, 60 (cap).
        let later = t0 + chrono::Duration::minutes(5);
        for expected in [10, 20, 40, 60, 60] {
            record_timer_failure(&mut st, later);
            let delay = backoff_delay_minutes(st.consecutive_timer_failures);
            assert_eq!(delay, expected);
            assert_eq!(
                st.next_timer_attempt,
                Some(later + chrono::Duration::minutes(expected))
            );
        }

        // Success resets failures and clears the gate.
        record_timer_success(&mut st);
        assert_eq!(st.consecutive_timer_failures, 0);
        assert_eq!(st.next_timer_attempt, None);
        assert!(timer_attempt_allowed(t0, st.next_timer_attempt));
    }
}
