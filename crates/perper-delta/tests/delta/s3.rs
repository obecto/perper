//! A small S3-compatible server over real HTTP, for the parts of the protocol
//! the crate relies on: conditional creation, multipart uploads, paged
//! listing, ranged reads and bulk deletion.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use perper_delta::config::{ChecksumMode, ConditionalPut, Credentials, S3Config};
use url::form_urlencoded;

const PAGE: usize = 3;
const MODIFIED: &str = "Tue, 22 Dec 2026 10:00:00 GMT";

#[derive(Default)]
pub struct S3Server {
    objects: Mutex<BTreeMap<String, Bytes>>,
    /// The parts of unfinished uploads, by key and part number.
    pub uploads: Mutex<BTreeMap<String, BTreeMap<usize, Bytes>>>,
    /// The part of a multipart upload that is refused, counted from one.
    pub broken_part: AtomicUsize,
    /// Answers conditional creation like a store that ignores the header.
    pub ignore_conditions: bool,
    /// The listing page that answers with an error, counted from one.
    pub broken_page: AtomicUsize,
    pub pages: AtomicUsize,
    /// All requests together.
    pub requests: AtomicUsize,
    pub descriptor_reads: AtomicUsize,
    /// The checksum headers of the uploads.
    pub checksums: Mutex<Vec<String>>,
}

impl S3Server {
    /// Starts serving and returns the client configuration.
    pub async fn start(self) -> (Arc<Self>, S3Config) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = Arc::new(self);
        let state = Arc::clone(&server);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let state = Arc::clone(&state);
                        async move { Ok::<_, Infallible>(state.answer(request).await) }
                    });
                    // The client may drop a connection at any time.
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let config = S3Config {
            endpoint: Some(endpoint),
            allow_http: true,
            checksum_mode: ChecksumMode::WhenRequired,
            conditional_put: ConditionalPut::IfNoneMatch,
            credentials: Credentials::Static {
                access_key_id: "test".into(),
                secret_access_key: "test".into(),
                session_token: None,
            },
            retry: object_store::RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
            ..S3Config::new("bucket", "one")
        };
        (server, config)
    }

    pub fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    async fn answer(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let (parts, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let path = parts.uri.path().trim_start_matches("/bucket");
        let key: String =
            form_urlencoded::parse(format!("k={}", &path[1.min(path.len())..]).as_bytes())
                .map(|(_, value)| value.into_owned())
                .collect();
        let query: BTreeMap<String, String> =
            form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
        let header = |name: &str| {
            parts
                .headers
                .get(name)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        match parts.method {
            Method::GET if query.contains_key("list-type") => self.list(&query),
            Method::GET | Method::HEAD => {
                let Some(bytes) = self.objects.lock().unwrap().get(&key).cloned() else {
                    return status(
                        StatusCode::NOT_FOUND,
                        "<Error><Code>NoSuchKey</Code></Error>",
                    );
                };
                if key.contains("catalog/") && parts.method == Method::GET {
                    self.descriptor_reads.fetch_add(1, Ordering::SeqCst);
                }
                let total = bytes.len();
                let (code, range, bytes) = match header("range") {
                    Some(range) => {
                        let (from, to) = parse_range(&range, total);
                        let text = format!("bytes {from}-{}/{total}", to - 1);
                        (
                            StatusCode::PARTIAL_CONTENT,
                            Some(text),
                            bytes.slice(from..to),
                        )
                    }
                    None => (StatusCode::OK, None, bytes),
                };
                let mut response = Response::builder()
                    .status(code)
                    .header("etag", etag(&bytes))
                    .header("last-modified", MODIFIED)
                    .header("content-length", bytes.len());
                if let Some(range) = range {
                    response = response.header("content-range", range);
                }
                let body = if parts.method == Method::HEAD {
                    Bytes::new()
                } else {
                    bytes
                };
                response.body(Full::new(body)).unwrap()
            }
            Method::PUT if query.contains_key("uploadId") => {
                let part: usize = query["partNumber"].parse().unwrap();
                if part == self.broken_part.load(Ordering::SeqCst) {
                    return status(StatusCode::FORBIDDEN, "");
                }
                let tag = etag(&body);
                let mut uploads = self.uploads.lock().unwrap();
                let Some(upload) = uploads.get_mut(&key) else {
                    return status(StatusCode::NOT_FOUND, "");
                };
                upload.insert(part, body);
                Response::builder()
                    .header("etag", tag)
                    .body(Full::default())
                    .unwrap()
            }
            Method::DELETE if query.contains_key("uploadId") => {
                self.uploads.lock().unwrap().remove(&key);
                status(StatusCode::NO_CONTENT, "")
            }
            Method::POST if query.contains_key("uploads") => {
                let answer = "<InitiateMultipartUploadResult><UploadId>1</UploadId></InitiateMultipartUploadResult>";
                self.uploads.lock().unwrap().insert(key, BTreeMap::new());
                status(StatusCode::OK, answer)
            }
            Method::POST if query.contains_key("uploadId") => {
                let parts = self.uploads.lock().unwrap().remove(&key).unwrap();
                let whole = Bytes::from(parts.into_values().collect::<Vec<_>>().concat());
                let tag = etag(&whole).replace('"', "&quot;");
                self.objects.lock().unwrap().insert(key, whole);
                let answer = format!(
                    "<CompleteMultipartUploadResult><ETag>{tag}</ETag></CompleteMultipartUploadResult>"
                );
                status(StatusCode::OK, &answer)
            }
            Method::PUT => {
                self.checksums
                    .lock()
                    .unwrap()
                    .extend(header("x-amz-checksum-sha256"));
                let mut objects = self.objects.lock().unwrap();
                let conditional = header("if-none-match").as_deref() == Some("*");
                if conditional && !self.ignore_conditions && objects.contains_key(&key) {
                    return status(StatusCode::PRECONDITION_FAILED, "");
                }
                let tag = etag(&body);
                objects.insert(key, body);
                Response::builder()
                    .header("etag", tag)
                    .body(Full::default())
                    .unwrap()
            }
            Method::POST if query.contains_key("delete") => {
                let text = String::from_utf8(body.to_vec()).unwrap();
                let mut answer = String::from("<DeleteResult>");
                for part in text.split("<Key>").skip(1) {
                    let key = part.split("</Key>").next().unwrap();
                    self.objects.lock().unwrap().remove(key);
                    write!(answer, "<Deleted><Key>{key}</Key></Deleted>").unwrap();
                }
                status(StatusCode::OK, &(answer + "</DeleteResult>"))
            }
            method => panic!("unexpected request {method} {}", parts.uri),
        }
    }

    fn list(&self, query: &BTreeMap<String, String>) -> Response<Full<Bytes>> {
        let page = self.pages.fetch_add(1, Ordering::SeqCst) + 1;
        if page == self.broken_page.load(Ordering::SeqCst) {
            return status(
                StatusCode::FORBIDDEN,
                "<Error><Code>AccessDenied</Code></Error>",
            );
        }
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        let after = query
            .get("continuation-token")
            .or_else(|| query.get("start-after"))
            .cloned()
            .unwrap_or_default();
        let mut entries: BTreeMap<String, Option<Bytes>> = BTreeMap::new();
        for (key, bytes) in self.objects.lock().unwrap().iter() {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            match rest.split_once('/') {
                Some((directory, _)) if query.contains_key("delimiter") => {
                    entries.insert(format!("{prefix}{directory}/"), None);
                }
                _ => {
                    entries.insert(key.clone(), Some(bytes.clone()));
                }
            }
        }
        let mut left = entries
            .into_iter()
            .filter(|(key, _)| *key > after)
            .peekable();
        let mut answer = String::from("<ListBucketResult>");
        let mut last = String::new();
        for (key, bytes) in left.by_ref().take(PAGE) {
            match bytes {
                Some(bytes) => write!(
                    answer,
                    "<Contents><Key>{key}</Key><Size>{}</Size><LastModified>2026-12-22T10:00:00.000Z</LastModified><ETag>{}</ETag></Contents>",
                    bytes.len(),
                    etag(&bytes).replace('"', "&quot;")
                ),
                None => write!(answer, "<CommonPrefixes><Prefix>{key}</Prefix></CommonPrefixes>"),
            }
            .unwrap();
            last = key;
        }
        if left.peek().is_some() {
            write!(
                answer,
                "<NextContinuationToken>{last}</NextContinuationToken>"
            )
            .unwrap();
        }
        status(StatusCode::OK, &(answer + "</ListBucketResult>"))
    }
}

fn status(code: StatusCode, body: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(code)
        .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
        .unwrap()
}

fn etag(bytes: &Bytes) -> String {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("\"{:x}\"", hasher.finish())
}

fn parse_range(header: &str, total: usize) -> (usize, usize) {
    let (from, to) = header
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    match (from.parse::<usize>(), to.parse::<usize>()) {
        (Ok(from), Ok(to)) => (from, (to + 1).min(total)),
        (Ok(from), Err(_)) => (from, total),
        (Err(_), Ok(suffix)) => (total.saturating_sub(suffix), total),
        _ => panic!("range {header}"),
    }
}
