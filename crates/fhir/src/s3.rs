//! Talk to an S3-compatible store: AWS S3, MinIO, Cloudflare R2, Ceph, Garage, SeaweedFS,
//! Backblaze B2, Wasabi and anything else that accepts AWS Signature V4. There is no SDK: the
//! signer is in this file.
//!
//! Two users:
//!
//! - Packages. A package source is `s3://bucket/prefix`. The objects use the same layout as a
//!   package registry: `<prefix>/<name>/<version>` holds the `.tgz`, read with a signed `GET`.
//! - Object storage (`[objects]`, see `objects.rs`): [`S3Client`] puts, gets, lists and deletes
//!   objects, uploads large ones in parts, and presigns `GET` URLs.
//!
//! Settings, all from the environment so secrets stay out of the config file:
//!
//! - `REFHIR_S3_ACCESS_KEY_ID` / `REFHIR_S3_SECRET_ACCESS_KEY` (and `REFHIR_S3_SESSION_TOKEN`
//!   for temporary keys); the `AWS_*` names work too. Without keys the request is unsigned,
//!   which suits a public bucket.
//! - `REFHIR_S3_ENDPOINT` (or `AWS_ENDPOINT_URL_S3` / `AWS_ENDPOINT_URL`): the store's URL.
//!   Requests are then path-style, which MinIO and most others need. Unset means AWS S3.
//! - `REFHIR_S3_REGION` (or `AWS_REGION`): part of the signature. Default `us-east-1`; some
//!   stores want a specific value, such as `auto` for R2.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::BTreeMap;

use crate::error::FhirError;
use crate::npm::{hex, sha256_hex};
use crate::objects::{BlobError, Listed};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[derive(Clone, PartialEq, Eq)]
struct Keys {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keys")
    }
}

/// Everything read from the environment, so it can be tested without touching it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    region: String,
    /// `https://host[:port]` of an S3-compatible service.
    endpoint: Option<String>,
    keys: Option<Keys>,
}

impl Settings {
    fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, FhirError> {
        Self::resolve(get, None, None)
    }

    /// The settings for `[objects]`: `REFHIR_S3_*` first, then the configuration file, then the
    /// `AWS_*` names. Keys come only from the environment.
    pub(crate) fn resolve(
        get: &dyn Fn(&str) -> Option<String>,
        file_endpoint: Option<&str>,
        file_region: Option<&str>,
    ) -> Result<Self, FhirError> {
        let file =
            |value: Option<&str>| value.map(str::to_string).filter(|value| !value.is_empty());
        let first = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| get(name).filter(|value| !value.is_empty()))
        };
        let keys = match (
            first(&["REFHIR_S3_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"]),
            first(&["REFHIR_S3_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"]),
        ) {
            (Some(access_key), Some(secret_key)) => Some(Keys {
                access_key,
                secret_key,
                session_token: first(&["REFHIR_S3_SESSION_TOKEN", "AWS_SESSION_TOKEN"]),
            }),
            (None, None) => None,
            _ => {
                return Err(FhirError::Invalid(
                    "S3 credentials need both an access key id and a secret access key".into(),
                ));
            }
        };
        let endpoint = first(&["REFHIR_S3_ENDPOINT"])
            .or_else(|| file(file_endpoint))
            .or_else(|| first(&["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]))
            .map(|value| value.trim_end_matches('/').to_string());
        if let Some(endpoint) = &endpoint {
            if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
                return Err(FhirError::Invalid(format!(
                    "S3 endpoint {endpoint} must start with http:// or https://"
                )));
            }
        }
        Ok(Self {
            region: first(&["REFHIR_S3_REGION"])
                .or_else(|| file(file_region))
                .or_else(|| first(&["AWS_REGION", "AWS_DEFAULT_REGION"]))
                .unwrap_or_else(|| "us-east-1".into()),
            endpoint,
            keys,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct S3Source {
    bucket: Bucket,
    /// Empty, or ends with `/`.
    prefix: String,
}

/// One object to fetch: where, and what to sign.
pub(crate) struct S3Object {
    pub url: String,
    host: String,
    path: String,
}

impl S3Source {
    /// `Some` when `location` is an `s3://` URL.
    pub(crate) fn from_location(location: &str) -> Option<Result<Self, FhirError>> {
        let rest = location.strip_prefix("s3://")?;
        Some(Self::parse(rest, &|name| std::env::var(name).ok()))
    }

    fn parse(rest: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Self, FhirError> {
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        if bucket.is_empty() {
            return Err(FhirError::Invalid(
                "package registry s3:// needs a bucket: s3://bucket/prefix".into(),
            ));
        }
        let prefix = prefix.trim_matches('/');
        Ok(Self {
            bucket: Bucket {
                name: bucket.to_string(),
                settings: Settings::from_lookup(env)?,
            },
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
        })
    }

    /// The object `<prefix><name>/<version>`.
    pub(crate) fn object(&self, name: &str, version: &str) -> S3Object {
        self.bucket
            .object(&format!("{}{name}/{version}", self.prefix))
    }

    /// Request headers for a `GET` of `object` at `now` (Unix seconds). Empty when unsigned.
    pub(crate) fn headers(&self, object: &S3Object, now: u64) -> Vec<(String, String)> {
        self.bucket.headers("GET", object, &[], EMPTY_SHA256, now)
    }
}

/// A bucket: how to address its objects and how to sign requests for them.
#[derive(Clone, Debug)]
pub(crate) struct Bucket {
    name: String,
    settings: Settings,
}

impl Bucket {
    pub(crate) fn new(name: &str, settings: Settings) -> Self {
        Self {
            name: name.to_string(),
            settings,
        }
    }

    /// The object at `key`. An empty key is the bucket itself, for `ListObjectsV2`.
    pub(crate) fn object(&self, key: &str) -> S3Object {
        let encoded = uri_encode_path(key);
        let region = &self.settings.region;
        let bucket = uri_encode(&self.name);
        let (origin, path) = match &self.settings.endpoint {
            Some(endpoint) => {
                // A gateway may serve S3 under a path prefix. It is part of the request path
                // and so of what is signed; only the authority is the host.
                let (origin, base) = split_endpoint(endpoint);
                let path = if key.is_empty() {
                    format!("{base}/{bucket}")
                } else {
                    format!("{base}/{bucket}/{encoded}")
                };
                (origin, path)
            }
            // Dots in a bucket name break the wildcard certificate of virtual-hosted style.
            None if self.name.contains('.') => (
                format!("https://s3.{region}.amazonaws.com"),
                if key.is_empty() {
                    format!("/{bucket}")
                } else {
                    format!("/{bucket}/{encoded}")
                },
            ),
            None => (
                format!("https://{}.s3.{region}.amazonaws.com", self.name),
                format!("/{encoded}"),
            ),
        };
        let host = origin
            .split_once("://")
            .map(|(_, host)| host)
            .unwrap_or(&origin)
            .to_string();
        S3Object {
            url: format!("{origin}{path}"),
            host,
            path,
        }
    }

    /// Request headers for `method` on `object` with `query`, for a body whose SHA-256 (hex) is
    /// `payload`, at `now` (Unix seconds). Empty when there are no keys.
    pub(crate) fn headers(
        &self,
        method: &str,
        object: &S3Object,
        query: &[(String, String)],
        payload: &str,
        now: u64,
    ) -> Vec<(String, String)> {
        let Some(keys) = &self.settings.keys else {
            return Vec::new();
        };
        let region = &self.settings.region;
        let (amz_date, date) = amz_timestamps(now);
        let mut headers = BTreeMap::new();
        headers.insert("host".to_string(), object.host.clone());
        headers.insert("x-amz-content-sha256".to_string(), payload.to_string());
        headers.insert("x-amz-date".to_string(), amz_date.clone());
        if let Some(token) = &keys.session_token {
            headers.insert("x-amz-security-token".to_string(), token.clone());
        }
        let request = Canonical {
            method,
            path: &object.path,
            query: &canonical_query(query),
            headers: &headers,
            payload,
        };
        let (signature, signed) = sign(keys, region, &request, &amz_date, &date);
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{date}/{region}/s3/aws4_request, SignedHeaders={signed}, Signature={signature}",
            keys.access_key
        );
        // `host` is added by the HTTP client; everything else is sent as signed.
        headers
            .into_iter()
            .filter(|(name, _)| name != "host")
            .chain([("authorization".to_string(), authorization)])
            .collect()
    }

    /// A presigned `GET` URL for `key` that works for `expires` seconds from `now`: Signature V4
    /// in the query string. `None` without keys.
    pub(crate) fn presign_get(&self, key: &str, expires: u64, now: u64) -> Option<String> {
        self.presign(&self.object(key), expires, now, &[])
    }

    /// [`presign_get`](Self::presign_get) for an answer that is a download of `content_type`: S3
    /// sends the type and `Content-Disposition: attachment` that the signed URL names.
    pub(crate) fn presign_download_at(
        &self,
        key: &str,
        expires: u64,
        now: u64,
        content_type: &str,
    ) -> Option<String> {
        let extra = [
            (
                "response-content-disposition".to_string(),
                "attachment".to_string(),
            ),
            (
                "response-content-type".to_string(),
                content_type.to_string(),
            ),
        ];
        self.presign(&self.object(key), expires, now, &extra)
    }

    fn presign(
        &self,
        object: &S3Object,
        expires: u64,
        now: u64,
        extra: &[(String, String)],
    ) -> Option<String> {
        let keys = self.settings.keys.as_ref()?;
        let region = &self.settings.region;
        let (amz_date, date) = amz_timestamps(now);
        let mut query = vec![
            (
                "X-Amz-Algorithm".to_string(),
                "AWS4-HMAC-SHA256".to_string(),
            ),
            (
                "X-Amz-Credential".to_string(),
                format!("{}/{date}/{region}/s3/aws4_request", keys.access_key),
            ),
            ("X-Amz-Date".to_string(), amz_date.clone()),
            // AWS accepts at most seven days.
            (
                "X-Amz-Expires".to_string(),
                expires.clamp(1, 604_800).to_string(),
            ),
            ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
        ];
        if let Some(token) = &keys.session_token {
            query.push(("X-Amz-Security-Token".to_string(), token.clone()));
        }
        query.extend(extra.iter().cloned());
        let canonical = canonical_query(&query);
        let headers = BTreeMap::from([("host".to_string(), object.host.clone())]);
        let request = Canonical {
            method: "GET",
            path: &object.path,
            query: &canonical,
            headers: &headers,
            payload: UNSIGNED_PAYLOAD,
        };
        let (signature, _) = sign(keys, region, &request, &amz_date, &date);
        Some(format!(
            "{}?{canonical}&X-Amz-Signature={signature}",
            object.url
        ))
    }
}

const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// The S3 operations object storage needs, over one bucket.
pub(crate) struct S3Client {
    bucket: Bucket,
    agent: ureq::Agent,
}

/// How many times a request that failed for a reason that may pass is sent in all.
const ATTEMPTS: u32 = 3;

impl S3Client {
    pub(crate) fn new(bucket: Bucket) -> Self {
        Self {
            bucket,
            agent: ureq::AgentBuilder::new()
                .timeout_connect(std::time::Duration::from_secs(10))
                .timeout_read(std::time::Duration::from_secs(120))
                .timeout_write(std::time::Duration::from_secs(120))
                .redirects(0)
                .build(),
        }
    }

    /// Sends one signed request, again when it fails for a reason that may pass.
    fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        body: &[u8],
        content_type: Option<&str>,
    ) -> Result<ureq::Response, BlobError> {
        self.send_hashed(method, key, query, body, content_type, None)
    }

    /// [`send`](Self::send) with the body's SHA-256 already worked out.
    fn send_hashed(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        body: &[u8],
        content_type: Option<&str>,
        sha256: Option<&str>,
    ) -> Result<ureq::Response, BlobError> {
        let object = self.bucket.object(key);
        let payload = match sha256 {
            Some(hash) => hash.to_ascii_lowercase(),
            None if body.is_empty() => EMPTY_SHA256.to_string(),
            None => sha256_hex(body),
        };
        let url = if query.is_empty() {
            object.url.clone()
        } else {
            format!("{}?{}", object.url, canonical_query(query))
        };
        let mut last = BlobError::Unavailable(format!("{method} {key}: no attempt"));
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100 << attempt));
            }
            let mut request = self.agent.request(method, &url).set("User-Agent", "refhir");
            for (name, value) in self
                .bucket
                .headers(method, &object, query, &payload, unix_now())
            {
                request = request.set(&name, &value);
            }
            if let Some(content_type) = content_type {
                request = request.set("Content-Type", content_type);
            }
            let sent = if body.is_empty() && method != "PUT" && method != "POST" {
                request.call()
            } else {
                request.send_bytes(body)
            };
            match sent {
                Ok(response) => return Ok(response),
                Err(ureq::Error::Status(404, _)) => return Err(BlobError::NotFound),
                Err(ureq::Error::Status(code, response)) => {
                    let detail = s3_error_code(response);
                    last = BlobError::Unavailable(format!("{method} {key}: HTTP {code}{detail}"));
                    // 408, 429 and 5xx may pass. Anything else is the request or the setup.
                    if !(code == 408 || code == 429 || code >= 500) {
                        return Err(last);
                    }
                }
                Err(ureq::Error::Transport(err)) => {
                    last = BlobError::Unavailable(format!("{method} {key}: {err}"));
                }
            }
        }
        Err(last)
    }

    /// `PutObject` with the SHA-256 of `body` signed.
    pub(crate) fn put_object(
        &self,
        key: &str,
        body: &[u8],
        content_type: &str,
    ) -> Result<(), BlobError> {
        self.send("PUT", key, &[], body, Some(content_type))
            .map(|_| ())
    }

    /// [`put_object`](Self::put_object) with the SHA-256 of `body` given.
    pub(crate) fn put_object_hashed(
        &self,
        key: &str,
        body: &[u8],
        content_type: &str,
        sha256: &str,
    ) -> Result<(), BlobError> {
        self.send_hashed("PUT", key, &[], body, Some(content_type), Some(sha256))
            .map(|_| ())
    }

    /// Multipart upload: `CreateMultipartUpload`, then `UploadPart` for each part that `next`
    /// fills, then `CompleteMultipartUpload`. An upload that fails is aborted.
    pub(crate) fn put_parts(
        &self,
        key: &str,
        content_type: &str,
        first: Vec<u8>,
        next: &mut dyn FnMut() -> Result<Option<Vec<u8>>, BlobError>,
    ) -> Result<(), BlobError> {
        let created = self.send(
            "POST",
            key,
            &[("uploads".to_string(), String::new())],
            &[],
            Some(content_type),
        )?;
        let body = read_text(created)?;
        let upload = xml_values(&body, "UploadId")
            .into_iter()
            .next()
            .ok_or_else(|| BlobError::Unavailable(format!("{key}: the store gave no UploadId")))?;
        let uploaded = (|| {
            let mut etags = Vec::new();
            let mut part = Some(first);
            while let Some(bytes) = part {
                let number = etags.len() + 1;
                let response = self.send(
                    "PUT",
                    key,
                    &[
                        ("partNumber".to_string(), number.to_string()),
                        ("uploadId".to_string(), upload.clone()),
                    ],
                    &bytes,
                    None,
                )?;
                let etag = response.header("ETag").unwrap_or("").to_string();
                etags.push(etag);
                part = next()?;
            }
            let mut complete = String::from("<CompleteMultipartUpload>");
            for (index, etag) in etags.iter().enumerate() {
                complete.push_str(&format!(
                    "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                    index + 1,
                    xml_escape(etag)
                ));
            }
            complete.push_str("</CompleteMultipartUpload>");
            let response = self.send(
                "POST",
                key,
                &[("uploadId".to_string(), upload.clone())],
                complete.as_bytes(),
                Some("application/xml"),
            )?;
            // A store may answer 200 and put the failure in the body.
            let body = read_text(response)?;
            if body.contains("<Error>") {
                return Err(BlobError::Unavailable(format!(
                    "{key}: the store did not complete the upload: {}",
                    xml_values(&body, "Code").join(", ")
                )));
            }
            Ok(())
        })();
        if uploaded.is_err() {
            let _ = self.send(
                "DELETE",
                key,
                &[("uploadId".to_string(), upload)],
                &[],
                None,
            );
        }
        uploaded
    }

    /// `GetObject`: the body, read as it arrives.
    pub(crate) fn get_object(
        &self,
        key: &str,
    ) -> Result<Box<dyn std::io::Read + Send + Sync>, BlobError> {
        Ok(self.send("GET", key, &[], &[], None)?.into_reader())
    }

    /// `DeleteObject`. An object that is not there is deleted already.
    pub(crate) fn delete_object(&self, key: &str) -> Result<(), BlobError> {
        match self.send("DELETE", key, &[], &[], None) {
            Ok(_) | Err(BlobError::NotFound) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// `ListObjectsV2` of every object under `prefix`, a page at a time.
    pub(crate) fn list_objects(&self, prefix: &str) -> Result<Vec<Listed>, BlobError> {
        let mut listed = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("prefix".to_string(), prefix.to_string()),
            ];
            if let Some(token) = &token {
                query.push(("continuation-token".to_string(), token.clone()));
            }
            let body = read_text(self.send("GET", "", &query, &[], None)?)?;
            for contents in xml_values(&body, "Contents") {
                let key = xml_values(&contents, "Key").into_iter().next();
                let modified = xml_values(&contents, "LastModified")
                    .into_iter()
                    .next()
                    .and_then(|text| iso_seconds(&text));
                let bytes = xml_values(&contents, "Size")
                    .into_iter()
                    .next()
                    .and_then(|text| text.parse().ok());
                if let (Some(key), Some(modified)) = (key, modified) {
                    listed.push(Listed {
                        key,
                        modified,
                        bytes,
                    });
                }
            }
            let truncated =
                xml_values(&body, "IsTruncated").first().map(String::as_str) == Some("true");
            token = xml_values(&body, "NextContinuationToken")
                .into_iter()
                .next();
            if !truncated || token.is_none() {
                return Ok(listed);
            }
        }
    }

    pub(crate) fn presign_get(&self, key: &str, ttl: std::time::Duration) -> Option<String> {
        self.bucket.presign_get(key, ttl.as_secs(), unix_now())
    }

    pub(crate) fn presign_download(
        &self,
        key: &str,
        ttl: std::time::Duration,
        content_type: &str,
    ) -> Option<String> {
        self.bucket
            .presign_download_at(key, ttl.as_secs(), unix_now(), content_type)
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// The largest response body read as text: a listing page of 1000 keys is about 300 KiB.
const MAX_TEXT: u64 = 16 * 1024 * 1024;

fn read_text(response: ureq::Response) -> Result<String, BlobError> {
    use std::io::Read as _;
    let mut text = String::new();
    response
        .into_reader()
        .take(MAX_TEXT)
        .read_to_string(&mut text)
        .map_err(|err| BlobError::Unavailable(format!("reading the store's answer: {err}")))?;
    Ok(text)
}

/// `: Code` from an S3 error body, or nothing.
fn s3_error_code(response: ureq::Response) -> String {
    read_text(response)
        .ok()
        .and_then(|body| xml_values(&body, "Code").into_iter().next())
        .map(|code| format!(": {code}"))
        .unwrap_or_default()
}

/// The text of every `<tag>` element in `xml`, unescaped. Enough for the flat answers of S3.
fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut values = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        values.push(xml_unescape(&after[..end]));
        rest = &after[end + close.len()..];
    }
    values
}

fn xml_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#34;", "\"")
        .replace("&amp;", "&")
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Unix seconds of `YYYY-MM-DDTHH:MM:SS[.fff]Z`.
fn iso_seconds(text: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()
}

/// Split `scheme://host[:port][/path]` into the origin (`scheme://host[:port]`) and the path
/// prefix (empty, or starting with `/` and without a trailing one). A default port is dropped
/// because HTTP clients do not send it in the Host header, so it must not be signed either.
fn split_endpoint(endpoint: &str) -> (String, String) {
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("https", endpoint));
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let default_port = if scheme == "http" { ":80" } else { ":443" };
    let authority = authority.strip_suffix(default_port).unwrap_or(authority);
    let path = path.trim_matches('/');
    let path = if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    };
    (format!("{scheme}://{authority}"), path)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// What a request signs: its canonical form, apart from the time and the scope.
struct Canonical<'a> {
    method: &'a str,
    /// Already URI-encoded.
    path: &'a str,
    /// Already canonical (see [`canonical_query`]).
    query: &'a str,
    /// Lower-case names with trimmed values. Must include `host`.
    headers: &'a BTreeMap<String, String>,
    /// The hex SHA-256 of the body, or `UNSIGNED-PAYLOAD`.
    payload: &'a str,
}

/// AWS Signature V4. Returns the signature and the signed header list.
fn sign(
    keys: &Keys,
    region: &str,
    request: &Canonical<'_>,
    amz_date: &str,
    date: &str,
) -> (String, String) {
    let signed = request
        .headers
        .keys()
        .cloned()
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers: String = request
        .headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let canonical_request = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed}\n{}",
        request.method, request.path, request.query, request.payload
    );
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let mut key = hmac_sha256(
        format!("AWS4{}", keys.secret_key).as_bytes(),
        date.as_bytes(),
    );
    for part in [region, "s3", "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    (hex(&hmac_sha256(&key, to_sign.as_bytes())), signed)
}

/// The canonical query string: each name and value URI-encoded, sorted by name, then by value.
fn canonical_query(query: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(name, value)| (uri_encode(name), uri_encode(value)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// `(YYYYMMDDTHHMMSSZ, YYYYMMDD)` for a Unix time in seconds.
fn amz_timestamps(secs: u64) -> (String, String) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let stamp = format!(
        "{date}T{:02}{:02}{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    );
    (stamp, date)
}

fn uri_encode(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn uri_encode_path(key: &str) -> String {
    key.split('/').map(uri_encode).collect::<Vec<_>>().join("/")
}

#[cfg(any(test, feature = "fake-s3"))]
impl Settings {
    /// Fixed keys and a set endpoint, so a test never reads the environment.
    pub(crate) fn for_test(endpoint: &str) -> Self {
        Self {
            region: "eu-west-1".into(),
            endpoint: Some(endpoint.into()),
            keys: Some(Keys {
                access_key: "TESTKEY".into(),
                secret_key: "testsecret".into(),
                session_token: None,
            }),
        }
    }
}

#[cfg(test)]
impl S3Source {
    /// A source for `endpoint` with fixed keys, so a test never reads the environment.
    pub(crate) fn for_test(endpoint: &str) -> Self {
        Self {
            bucket: Bucket::new("packages", Settings::for_test(endpoint)),
            prefix: "fhir/".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn example_keys() -> Keys {
        Keys {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }
    }

    #[test]
    fn signature_matches_the_aws_documented_get_object_example() {
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html
        let headers = BTreeMap::from([
            (
                "host".to_string(),
                "examplebucket.s3.amazonaws.com".to_string(),
            ),
            ("range".to_string(), "bytes=0-9".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ]);
        let (signature, signed) = sign(
            &example_keys(),
            "us-east-1",
            &Canonical {
                method: "GET",
                path: "/test.txt",
                query: "",
                headers: &headers,
                payload: EMPTY_SHA256,
            },
            "20130524T000000Z",
            "20130524",
        );
        assert_eq!(signed, "host;range;x-amz-content-sha256;x-amz-date");
        assert_eq!(
            signature,
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    fn signed(
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
    ) -> (String, String) {
        let headers: BTreeMap<String, String> = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let query: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let payload = headers["x-amz-content-sha256"].clone();
        sign(
            &example_keys(),
            "us-east-1",
            &Canonical {
                method,
                path,
                query: &canonical_query(&query),
                headers: &headers,
                payload: &payload,
            },
            "20130524T000000Z",
            "20130524",
        )
    }

    #[test]
    fn signature_matches_the_aws_documented_put_object_example() {
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html
        let payload = sha256_hex(b"Welcome to Amazon S3.");
        assert_eq!(
            payload,
            "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
        );
        let (signature, signed_headers) = signed(
            "PUT",
            &format!("/{}", uri_encode_path("test$file.text")),
            &[],
            &[
                ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("host", "examplebucket.s3.amazonaws.com"),
                ("x-amz-content-sha256", &payload),
                ("x-amz-date", "20130524T000000Z"),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
        );
        assert_eq!(
            signed_headers,
            "date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class"
        );
        assert_eq!(
            signature,
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn signature_matches_the_aws_documented_query_examples() {
        // GET Bucket lifecycle: a parameter with no value.
        let base = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ];
        let (lifecycle, _) = signed("GET", "/", &[("lifecycle", "")], &base);
        assert_eq!(
            lifecycle,
            "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        );
        // GET Bucket (list objects): parameters are sorted by name.
        let (list, _) = signed("GET", "/", &[("prefix", "J"), ("max-keys", "2")], &base);
        assert_eq!(
            list,
            "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
    }

    #[test]
    fn a_presigned_url_matches_the_aws_documented_example() {
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-query-string-auth.html
        let bucket = Bucket::new(
            "examplebucket",
            Settings {
                region: "us-east-1".into(),
                endpoint: None,
                keys: Some(example_keys()),
            },
        );
        let object = S3Object {
            url: "https://examplebucket.s3.amazonaws.com/test.txt".into(),
            host: "examplebucket.s3.amazonaws.com".into(),
            path: "/test.txt".into(),
        };
        let url = bucket.presign(&object, 86_400, 1_369_353_600, &[]).unwrap();
        assert_eq!(
            url,
            "https://examplebucket.s3.amazonaws.com/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
        let unsigned = Bucket::new(
            "b",
            Settings {
                keys: None,
                ..bucket.settings.clone()
            },
        );
        assert!(unsigned.presign_get("a", 60, 0).is_none());
    }

    #[test]
    fn a_session_token_is_part_of_a_presigned_url() {
        let mut keys = example_keys();
        keys.session_token = Some("tok/en".into());
        let bucket = Bucket::new(
            "b",
            Settings {
                region: "auto".into(),
                endpoint: Some("http://127.0.0.1:9000".into()),
                keys: Some(keys),
            },
        );
        let url = bucket.presign_get("t/binary/ab", 300, 0).unwrap();
        assert!(
            url.starts_with("http://127.0.0.1:9000/b/t/binary/ab?"),
            "{url}"
        );
        assert!(url.contains("&X-Amz-Security-Token=tok%2Fen&"), "{url}");
        assert!(url.contains("X-Amz-Expires=300&"), "{url}");
    }

    #[test]
    fn a_download_url_signs_its_disposition_and_type() {
        let bucket = Bucket::new(
            "b",
            Settings {
                region: "auto".into(),
                endpoint: Some("http://127.0.0.1:9000".into()),
                keys: Some(example_keys()),
            },
        );
        let url = bucket
            .presign_download_at("t/binary/ab", 300, 0, "text/html")
            .unwrap();
        assert!(
            url.contains("response-content-disposition=attachment"),
            "{url}"
        );
        assert!(url.contains("response-content-type=text%2Fhtml"), "{url}");
        let (signed, signature) = url.rsplit_once("&X-Amz-Signature=").unwrap();
        assert!(!signed.is_empty());
        let plain = bucket.presign_get("t/binary/ab", 300, 0).unwrap();
        assert!(
            !plain.ends_with(signature),
            "the extra parameters are signed"
        );
    }

    #[test]
    fn the_bucket_itself_is_addressed_for_a_listing() {
        let path_style = Bucket::new("b", Settings::for_test("http://127.0.0.1:9000"));
        assert_eq!(path_style.object("").url, "http://127.0.0.1:9000/b");
        let aws = Bucket::new(
            "b",
            Settings {
                endpoint: None,
                ..Settings::for_test("x")
            },
        );
        assert_eq!(aws.object("").url, "https://b.s3.eu-west-1.amazonaws.com/");
    }

    #[test]
    fn the_file_sits_between_refhir_and_aws_names() {
        let lookup = env(&[
            ("AWS_REGION", "us-west-2"),
            ("AWS_ENDPOINT_URL", "http://aws.local"),
        ]);
        let from_file =
            Settings::resolve(&lookup, Some("https://r2.example.com"), Some("auto")).unwrap();
        assert_eq!(
            from_file.endpoint.as_deref(),
            Some("https://r2.example.com")
        );
        assert_eq!(from_file.region, "auto");
        let lookup = env(&[("REFHIR_S3_REGION", "eu-north-1")]);
        let refhir = Settings::resolve(&lookup, None, Some("auto")).unwrap();
        assert_eq!(refhir.region, "eu-north-1");
        assert_eq!(refhir.endpoint, None);
    }

    #[test]
    fn listing_answers_are_read() {
        let body = "<ListBucketResult><IsTruncated>true</IsTruncated>\
            <Contents><Key>t/binary/a&amp;b</Key><LastModified>2013-05-24T00:00:00.000Z</LastModified></Contents>\
            <Contents><Key>t/binary/c</Key><LastModified>2024-02-29T23:59:59Z</LastModified></Contents>\
            <NextContinuationToken>tok</NextContinuationToken></ListBucketResult>";
        let contents = xml_values(body, "Contents");
        assert_eq!(contents.len(), 2);
        assert_eq!(xml_values(&contents[0], "Key"), ["t/binary/a&b"]);
        assert_eq!(iso_seconds("2013-05-24T00:00:00.000Z"), Some(1_369_353_600));
        assert_eq!(iso_seconds("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        assert_eq!(iso_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_seconds("soon"), None);
        assert_eq!(xml_values(body, "NextContinuationToken"), ["tok"]);
    }

    #[test]
    fn timestamps_are_formatted_in_utc() {
        assert_eq!(
            amz_timestamps(1_369_353_600),
            ("20130524T000000Z".into(), "20130524".into())
        );
        // A leap day, and the end of a day.
        assert_eq!(amz_timestamps(1_709_251_199).0, "20240229T235959Z");
        assert_eq!(amz_timestamps(0).0, "19700101T000000Z");
    }

    fn source(rest: &str, endpoint: Option<&str>, keys: bool) -> S3Source {
        let mut source = S3Source::parse(rest, &env(&[])).unwrap();
        source.bucket.settings.endpoint = endpoint.map(str::to_string);
        source.bucket.settings.region = "eu-west-1".into();
        source.bucket.settings.keys = keys.then(example_keys);
        source
    }

    #[test]
    fn objects_use_the_registry_layout_under_the_prefix() {
        let aws = source("fhir-packages/r4/", None, true).object("hl7.fhir.r4.core", "4.0.1");
        assert_eq!(
            aws.url,
            "https://fhir-packages.s3.eu-west-1.amazonaws.com/r4/hl7.fhir.r4.core/4.0.1"
        );
        let dotted = source("my.bucket", None, true).object("a.b", "1.0.0-rc.1");
        assert_eq!(
            dotted.url,
            "https://s3.eu-west-1.amazonaws.com/my.bucket/a.b/1.0.0-rc.1"
        );
        let minio = source("packages/x", Some("http://127.0.0.1:9000"), true).object("a", "1");
        assert_eq!(minio.url, "http://127.0.0.1:9000/packages/x/a/1");
        assert_eq!(minio.host, "127.0.0.1:9000");
        // A path prefix is part of the request path (and so of the signature), not of the host.
        let gateway =
            source("packages", Some("https://gw.example.com/minio/"), true).object("a", "1");
        assert_eq!(gateway.url, "https://gw.example.com/minio/packages/a/1");
        assert_eq!(
            (gateway.host.as_str(), gateway.path.as_str()),
            ("gw.example.com", "/minio/packages/a/1")
        );
        // A default port is not sent in the Host header, so it must not be signed either.
        let https = source("b", Some("https://s3.example.com:443"), true).object("a", "1");
        assert_eq!(
            (https.url.as_str(), https.host.as_str()),
            ("https://s3.example.com/b/a/1", "s3.example.com")
        );
    }

    #[test]
    fn unsigned_without_keys_and_signed_with_them() {
        let object = source("b", None, false).object("a", "1");
        assert!(source("b", None, false).headers(&object, 0).is_empty());
        let headers = source("b", None, true).headers(&object, 1_369_353_600);
        let get = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(get("x-amz-date").as_deref(), Some("20130524T000000Z"));
        assert_eq!(get("x-amz-content-sha256").as_deref(), Some(EMPTY_SHA256));
        let authorization = get("authorization").unwrap();
        assert!(
            authorization.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/eu-west-1/s3/aws4_request"
            ),
            "{authorization}"
        );
        assert!(authorization.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date,"));
    }

    #[test]
    fn a_session_token_is_signed_and_sent() {
        let mut with_token = source("b", None, true);
        with_token
            .bucket
            .settings
            .keys
            .as_mut()
            .unwrap()
            .session_token = Some("tok".into());
        let object = with_token.object("a", "1");
        let headers = with_token.headers(&object, 0);
        assert!(headers
            .iter()
            .any(|(k, v)| k == "x-amz-security-token" && v == "tok"));
        let authorization = &headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        assert!(
            authorization.contains("x-amz-date;x-amz-security-token,"),
            "{authorization}"
        );
    }

    #[test]
    fn settings_come_from_the_environment() {
        let settings = Settings::from_lookup(&env(&[
            ("REFHIR_S3_ENDPOINT", "http://127.0.0.1:9000/"),
            ("REFHIR_S3_REGION", "auto"),
            ("REFHIR_S3_ACCESS_KEY_ID", "key"),
            ("REFHIR_S3_SECRET_ACCESS_KEY", "secret"),
        ]))
        .unwrap();
        assert_eq!(settings.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(settings.region, "auto");
        assert_eq!(
            settings.keys.as_ref().map(|k| k.access_key.as_str()),
            Some("key")
        );
        // The standard AWS names work as a fallback; REFHIR_S3_ wins when both are set.
        let aws = Settings::from_lookup(&env(&[
            ("AWS_ACCESS_KEY_ID", "a"),
            ("AWS_SECRET_ACCESS_KEY", "b"),
            ("AWS_ENDPOINT_URL_S3", "http://s3.local"),
            ("REFHIR_S3_ENDPOINT", "http://mine"),
        ]))
        .unwrap();
        assert_eq!(aws.endpoint.as_deref(), Some("http://mine"));
        assert_eq!(aws.region, "us-east-1");
        assert!(aws.keys.is_some());
        assert!(Settings::from_lookup(&env(&[])).unwrap().keys.is_none());
    }

    #[test]
    fn an_endpoint_without_a_scheme_is_rejected() {
        let err = Settings::from_lookup(&env(&[("REFHIR_S3_ENDPOINT", "minio:9000")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("http://"), "{err}");
        assert!(
            Settings::from_lookup(&env(&[("REFHIR_S3_ENDPOINT", "https://s3.example.com")]))
                .is_ok()
        );
    }

    #[test]
    fn half_a_key_pair_is_an_error() {
        assert!(Settings::from_lookup(&env(&[("REFHIR_S3_ACCESS_KEY_ID", "only")])).is_err());
        assert!(Settings::from_lookup(&env(&[("AWS_SECRET_ACCESS_KEY", "only")])).is_err());
    }

    #[test]
    fn a_location_needs_a_bucket_and_normalises_the_prefix() {
        assert!(S3Source::from_location("https://packages.fhir.org").is_none());
        assert!(S3Source::from_location("s3://").unwrap().is_err());
        let source = S3Source::parse("bucket//r4/x/", &env(&[])).unwrap();
        assert_eq!(
            (source.bucket.name.as_str(), source.prefix.as_str()),
            ("bucket", "r4/x/")
        );
        assert_eq!(S3Source::parse("bucket", &env(&[])).unwrap().prefix, "");
    }
}
