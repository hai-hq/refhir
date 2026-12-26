//! A small S3-compatible server in the process, for tests: path-style addresses, `PutObject`,
//! multipart upload, `GetObject`, `DeleteObject`, `ListObjectsV2` and presigned `GET` URLs.
//!
//! It checks that each request is signed and that `x-amz-content-sha256` is the SHA-256 of the
//! body. It does not check the signature itself: the AWS examples in `s3.rs` and the test against
//! a real store do.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::npm::hex;
use crate::objects::S3BlobStore;
use crate::s3::Settings;

#[derive(Default)]
struct State {
    objects: BTreeMap<String, (Vec<u8>, u64)>,
    uploads: BTreeMap<String, BTreeMap<u32, Vec<u8>>>,
    /// Requests as `METHOD path?query`.
    log: Vec<String>,
}

/// A running fake store. It stops with the process.
#[derive(Clone)]
pub struct FakeS3 {
    pub endpoint: String,
    pub bucket: String,
    state: Arc<Mutex<State>>,
    down: Arc<AtomicBool>,
    page_size: Arc<AtomicUsize>,
}

impl FakeS3 {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let fake = Self {
            endpoint,
            bucket: "refhir".into(),
            state: Arc::default(),
            down: Arc::default(),
            page_size: Arc::new(AtomicUsize::new(1000)),
        };
        let serving = fake.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let serving = serving.clone();
                std::thread::spawn(move || serving.connection(stream));
            }
        });
        fake
    }

    /// A store on this server, with test keys and no environment read.
    pub fn store(&self) -> S3BlobStore {
        S3BlobStore::with_settings(&self.bucket, Settings::for_test(&self.endpoint))
    }

    /// While `down`, every request is answered `503`.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// How many keys a page of a listing holds.
    pub fn set_page_size(&self, size: usize) {
        self.page_size.store(size.max(1), Ordering::SeqCst);
    }

    pub fn keys(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("state")
            .objects
            .keys()
            .cloned()
            .collect()
    }

    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        let state = self.state.lock().expect("state");
        state.objects.get(key).map(|(bytes, _)| bytes.clone())
    }

    /// Makes `key` look `seconds` older.
    pub fn age(&self, key: &str, seconds: u64) {
        let mut state = self.state.lock().expect("state");
        if let Some((_, modified)) = state.objects.get_mut(key) {
            *modified = modified.saturating_sub(seconds);
        }
    }

    /// Puts an object as another writer would.
    pub fn insert(&self, key: &str, bytes: &[u8]) {
        let mut state = self.state.lock().expect("state");
        state
            .objects
            .insert(key.to_string(), (bytes.to_vec(), now()));
    }

    /// The requests so far, as `METHOD path?query`.
    pub fn log(&self) -> Vec<String> {
        self.state.lock().expect("state").log.clone()
    }

    fn connection(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut writer = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("").to_string();
            let mut headers = BTreeMap::new();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 {
                    return;
                }
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            let length: usize = headers
                .get("content-length")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            let (status, extra, payload) = self.answer(&method, &target, &headers, &body);
            let mut head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
                payload.len()
            );
            for (name, value) in extra {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            if writer.write_all(head.as_bytes()).is_err() || writer.write_all(&payload).is_err() {
                return;
            }
        }
    }

    fn answer(
        &self,
        method: &str,
        target: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
    ) -> (&'static str, Vec<(String, String)>, Vec<u8>) {
        let error = |status: &'static str, code: &str| {
            (
                status,
                Vec::new(),
                format!("<Error><Code>{code}</Code></Error>").into_bytes(),
            )
        };
        self.state
            .lock()
            .expect("state")
            .log
            .push(format!("{method} {target}"));
        if self.down.load(Ordering::SeqCst) {
            return error("503 Service Unavailable", "SlowDown");
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let query: BTreeMap<String, String> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(name), decode(value))
            })
            .collect();
        let presigned = query.contains_key("X-Amz-Signature");
        if presigned {
            if method != "GET"
                || query.get("X-Amz-SignedHeaders").map(String::as_str) != Some("host")
            {
                return error("403 Forbidden", "SignatureDoesNotMatch");
            }
        } else {
            let signed = headers
                .get("authorization")
                .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 Credential=TESTKEY/"));
            let hash = headers.get("x-amz-content-sha256");
            if !signed || hash.map(String::as_str) != Some(hex(&Sha256::digest(body)).as_str()) {
                return error("403 Forbidden", "SignatureDoesNotMatch");
            }
        }
        let path = decode(path);
        let Some(rest) = path.strip_prefix(&format!("/{}", self.bucket)) else {
            return error("404 Not Found", "NoSuchBucket");
        };
        let key = rest.trim_start_matches('/').to_string();
        let mut state = self.state.lock().expect("state");
        match (method, key.is_empty()) {
            ("GET", true) => {
                let prefix = query.get("prefix").cloned().unwrap_or_default();
                let after = query.get("continuation-token").cloned().unwrap_or_default();
                let page = self.page_size.load(Ordering::SeqCst);
                let matching: Vec<(&String, &(Vec<u8>, u64))> = state
                    .objects
                    .iter()
                    .filter(|(key, _)| key.starts_with(&prefix) && key.as_str() > after.as_str())
                    .collect();
                let mut xml = String::from("<ListBucketResult>");
                for (key, (bytes, modified)) in matching.iter().take(page) {
                    xml.push_str(&format!(
                        "<Contents><Key>{}</Key><LastModified>{}</LastModified><Size>{}</Size>\
                         </Contents>",
                        key.replace('&', "&amp;"),
                        iso(*modified),
                        bytes.len()
                    ));
                }
                let truncated = matching.len() > page;
                xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
                if truncated {
                    xml.push_str(&format!(
                        "<NextContinuationToken>{}</NextContinuationToken>",
                        matching[page - 1].0
                    ));
                }
                xml.push_str("</ListBucketResult>");
                ("200 OK", Vec::new(), xml.into_bytes())
            }
            ("PUT", false) => match (query.get("partNumber"), query.get("uploadId")) {
                (Some(number), Some(upload)) => {
                    let Some(parts) = state.uploads.get_mut(upload) else {
                        return error("404 Not Found", "NoSuchUpload");
                    };
                    parts.insert(number.parse().unwrap_or(0), body.to_vec());
                    let etag = format!("\"{}\"", hex(&Sha256::digest(body)));
                    ("200 OK", vec![("ETag".into(), etag)], Vec::new())
                }
                _ => {
                    state.objects.insert(key, (body.to_vec(), now()));
                    ("200 OK", Vec::new(), Vec::new())
                }
            },
            ("POST", false) if query.contains_key("uploads") => {
                let upload = format!("upload-{}", state.uploads.len() + 1);
                state.uploads.insert(upload.clone(), BTreeMap::new());
                let xml = format!(
                    "<InitiateMultipartUploadResult><UploadId>{upload}</UploadId></InitiateMultipartUploadResult>"
                );
                ("200 OK", Vec::new(), xml.into_bytes())
            }
            ("POST", false) => {
                let Some(upload) = query.get("uploadId") else {
                    return error("400 Bad Request", "InvalidRequest");
                };
                let Some(parts) = state.uploads.remove(upload) else {
                    return error("404 Not Found", "NoSuchUpload");
                };
                let listed = String::from_utf8_lossy(body).matches("<Part>").count();
                if listed != parts.len() {
                    return error("400 Bad Request", "InvalidPart");
                }
                let whole: Vec<u8> = parts.into_values().flatten().collect();
                state.objects.insert(key, (whole, now()));
                (
                    "200 OK",
                    Vec::new(),
                    b"<CompleteMultipartUploadResult/>".to_vec(),
                )
            }
            ("GET", false) => match state.objects.get(&key) {
                Some((bytes, _)) => ("200 OK", Vec::new(), bytes.clone()),
                None => error("404 Not Found", "NoSuchKey"),
            },
            ("DELETE", false) => {
                if let Some(upload) = query.get("uploadId") {
                    state.uploads.remove(upload);
                } else {
                    state.objects.remove(&key);
                }
                ("204 No Content", Vec::new(), Vec::new())
            }
            _ => error("405 Method Not Allowed", "MethodNotAllowed"),
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if let Ok(byte) = u8::from_str_radix(text.get(index + 1..index + 3).unwrap_or(""), 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `YYYY-MM-DDTHH:MM:SS.000Z` for Unix seconds.
fn iso(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}
