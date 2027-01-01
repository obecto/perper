//! Where history is stored (spec §2.6, §5.3, §5.6).
//!
//! Everything lives below one root prefix in separate areas:
//!
//! - `tables/<stream>/`: Delta tables;
//! - `catalog/<family>/<stream>.json`: dataset descriptors;
//! - `artifacts/<stream>/<sha256>`: immutable external objects;
//! - `leases/<stream>/`: what `VACUUM` must spare (see [`crate::lease`]).
//!
//! `VACUUM` works inside one table directory, so it cannot reach the others.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use object_store::ClientConfigKey;
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, Checksum, S3ConditionalPut};
use object_store::local::LocalFileSystem;
use object_store::path::{Path, PathPart};
use object_store::{ObjectStore, RetryConfig};
use perper_core::identity::LogicalStreamId;
use url::Url;

use crate::error::{Error, Result};

/// How long a lease outlives its last renewal, unless configured otherwise.
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(10 * 60);

/// Everything needed to open a [`crate::storage::Storage`].
#[derive(Clone, Debug)]
pub struct StorageConfig {
    /// The file system or S3-compatible service.
    pub backend: Backend,
    /// The prefix below which all areas live. May be empty.
    pub root_prefix: String,
    /// The name of the access scope the credentials belong to. Local copies
    /// are never shared between scopes. This is a label, not a secret.
    pub access_scope: String,
    /// The local directory for cached immutable objects. Its real path is taken
    /// when the storage is opened.
    pub cache_dir: PathBuf,
    /// The size the cache is trimmed to. Unlimited when absent. If all processes
    /// that add to the same directory have the same limit, each one after the first
    /// can exceed it by a fiftieth. Copies that are being stored at the moment can
    /// exceed it for that time.
    pub cache_max_bytes: Option<u64>,
    /// How long the files of an open snapshot stay protected after its process
    /// died. Leases are renewed three times within this time. At least four
    /// seconds, because S3 reports times in whole seconds.
    pub lease_ttl: Duration,
}

/// The kind of store.
#[derive(Clone, Debug)]
pub enum Backend {
    /// A directory of the local file system. It must exist.
    Local {
        /// The directory.
        directory: PathBuf,
    },
    /// An S3-compatible service.
    S3(S3Config),
}

/// An S3-compatible endpoint.
#[derive(Clone, Debug)]
pub struct S3Config {
    /// The bucket.
    pub bucket: String,
    /// The region, as the service names it.
    pub region: String,
    /// The endpoint URL. When absent, [`Credentials::Environment`] also takes
    /// the endpoint from `AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL` or
    /// `AWS_ENDPOINT`, in this order. Without any of them AWS is used.
    /// It is part of what is stored and shown, so it must not hold a secret:
    /// see [`S3Config::check_endpoint`].
    pub endpoint: Option<String>,
    /// Whether plain HTTP endpoints are allowed.
    pub allow_http: bool,
    /// Whether the bucket is part of the host name instead of the path.
    pub virtual_hosted_style: bool,
    /// When uploads carry an additional checksum header.
    pub checksum_mode: ChecksumMode,
    /// How the service creates an object only when it does not exist.
    pub conditional_put: ConditionalPut,
    /// Where the credentials come from.
    pub credentials: Credentials,
    /// Retries of single requests.
    pub retry: RetryConfig,
}

/// The variables that name an endpoint, the most specific first.
const ENDPOINT_VARIABLES: [&str; 3] = ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL", "AWS_ENDPOINT"];

/// Settings that only the configuration decides. A variable of the same
/// meaning never reaches the client.
const CONFIGURED: [AmazonS3ConfigKey; 10] = [
    AmazonS3ConfigKey::Bucket,
    AmazonS3ConfigKey::Region,
    AmazonS3ConfigKey::DefaultRegion,
    AmazonS3ConfigKey::Endpoint,
    AmazonS3ConfigKey::S3Endpoint,
    AmazonS3ConfigKey::VirtualHostedStyleRequest,
    // It moves the client to other hosts. Directory buckets are not supported.
    AmazonS3ConfigKey::S3Express,
    AmazonS3ConfigKey::Checksum,
    AmazonS3ConfigKey::ConditionalPut,
    AmazonS3ConfigKey::Client(ClientConfigKey::AllowHttp),
];

/// A client configuration and the address it will talk to.
#[derive(Debug)]
pub(crate) struct ResolvedS3 {
    pub builder: AmazonS3Builder,
    /// The addressing style with the endpoint, or with the AWS region when no
    /// endpoint was named. Everything besides the bucket that decides about
    /// the URL of an object, so it tells apart buckets of the same name.
    pub address: String,
}

impl S3Config {
    /// A configuration with TLS, path-style addressing, no optional checksums,
    /// conditional writes and credentials from the environment.
    pub fn new(bucket: impl Into<String>, region: impl Into<String>) -> Self {
        Self {
            bucket: bucket.into(),
            region: region.into(),
            endpoint: None,
            allow_http: false,
            virtual_hosted_style: false,
            checksum_mode: ChecksumMode::WhenRequired,
            conditional_put: ConditionalPut::IfNoneMatch,
            credentials: Credentials::Environment,
            retry: RetryConfig::default(),
        }
    }

    /// Refuses an endpoint that cannot be used, or that has a user, a password,
    /// a query or a fragment. Those can be secrets, and the endpoint is written
    /// to logs and to the storage. So the error does not repeat it either.
    pub fn check_endpoint(endpoint: &str, allow_http: bool) -> Result<()> {
        let url = Url::parse(endpoint)
            .map_err(|error| Error::InvalidConfig(format!("the S3 endpoint: {error}")))?;
        if url.scheme() != "https" && !(url.scheme() == "http" && allow_http) {
            return Err(Error::InvalidConfig(
                "the S3 endpoint must use https (or http with allow_http)".into(),
            ));
        }
        let is_plain = url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none();
        if !is_plain {
            return Err(Error::InvalidConfig(
                "the S3 endpoint must not have a user, a password, a query or a fragment: \
                 give the credentials as access keys"
                    .into(),
            ));
        }
        Ok(())
    }

    /// The client configuration, with the environment read exactly once.
    pub(crate) fn resolve(&self) -> Result<ResolvedS3> {
        let variables = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| name.starts_with("AWS_"));
        self.resolve_with(&variables.collect())
    }

    fn resolve_with(&self, variables: &BTreeMap<String, String>) -> Result<ResolvedS3> {
        for (name, value) in [("bucket", &self.bucket), ("region", &self.region)] {
            if value.is_empty() {
                return Err(Error::InvalidConfig(format!("the S3 {name} is empty")));
            }
        }
        let mut builder = AmazonS3Builder::new();
        let mut endpoint = self.endpoint.as_ref();
        match &self.credentials {
            Credentials::Environment => {
                for (name, value) in variables {
                    // Variables of other tools are not settings of the client.
                    let Ok(key) = name.to_ascii_lowercase().parse::<AmazonS3ConfigKey>() else {
                        continue;
                    };
                    if !CONFIGURED.contains(&key) {
                        builder = builder.with_config(key, value);
                    }
                }
                let mut named = ENDPOINT_VARIABLES
                    .iter()
                    .filter_map(|name| variables.get(*name));
                endpoint = endpoint.or_else(|| named.find(|value| !value.is_empty()));
            }
            Credentials::Static {
                access_key_id,
                secret_access_key,
                session_token,
            } => {
                builder = builder
                    .with_access_key_id(access_key_id)
                    .with_secret_access_key(secret_access_key);
                if let Some(token) = session_token {
                    builder = builder.with_token(token);
                }
            }
        }
        if let Some(endpoint) = endpoint {
            Self::check_endpoint(endpoint, self.allow_http)?;
            builder = builder.with_endpoint(endpoint);
        }
        if self.checksum_mode == ChecksumMode::Sha256 {
            builder = builder.with_checksum_algorithm(Checksum::SHA256);
        }
        let builder = builder
            .with_bucket_name(&self.bucket)
            .with_region(&self.region)
            .with_allow_http(self.allow_http)
            .with_virtual_hosted_style_request(self.virtual_hosted_style)
            .with_retry(self.retry.clone())
            .with_conditional_put(match self.conditional_put {
                ConditionalPut::IfNoneMatch => S3ConditionalPut::ETagMatch,
                ConditionalPut::Unsupported => S3ConditionalPut::Disabled,
            });
        let style = if self.virtual_hosted_style {
            "virtual-hosted"
        } else {
            "path-style"
        };
        let endpoint = endpoint.map_or_else(|| format!("aws:{}", self.region), String::clone);
        Ok(ResolvedS3 {
            builder,
            address: format!("{style} {endpoint}"),
        })
    }
}

/// When uploads carry an additional checksum header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecksumMode {
    /// Only where the S3 protocol requires one. Some services reject
    /// the optional checksums that newer AWS clients send by default.
    #[default]
    WhenRequired,
    /// Every upload carries its SHA-256.
    Sha256,
}

/// Whether the service can create an object only when it does not exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConditionalPut {
    /// Through `If-None-Match: *`.
    #[default]
    IfNoneMatch,
    /// It cannot. The storage is readable, and every write returns
    /// [`Error::NoConditionalPut`].
    Unsupported,
}

/// S3 credentials. `Debug` never prints them.
#[derive(Clone)]
pub enum Credentials {
    /// The standard `AWS_*` environment variables, web identity or instance
    /// metadata. Other `AWS_*` client settings are honoured too, except those
    /// that have a field in [`S3Config`].
    Environment,
    /// Explicit keys.
    Static {
        /// The access key id.
        access_key_id: String,
        /// The secret key.
        secret_access_key: String,
        /// The session token of temporary credentials.
        session_token: Option<String>,
    },
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Environment => "Environment",
            Self::Static { .. } => "Static { <redacted> }",
        })
    }
}

/// A store and the address its paths start from.
pub(crate) struct OpenedBackend {
    pub store: Arc<dyn ObjectStore>,
    /// The URL of the empty path of `store`.
    pub root_url: Url,
    /// The directory or prefix all areas live below.
    pub base: Path,
    /// What tells two services with equal bucket names apart.
    pub address: String,
    /// The configured directory of a local store.
    pub directory: Option<PathBuf>,
}

impl OpenedBackend {
    /// The namespace of cached copies: whatever leads to other objects under
    /// the same path is part of it.
    pub(crate) fn store_root(&self) -> String {
        format!("{} {}{}", self.address, self.root_url, self.base)
    }
}

impl StorageConfig {
    pub(crate) fn open_backend(&self) -> Result<OpenedBackend> {
        let prefix = parse_prefix(&self.root_prefix)?;
        match &self.backend {
            Backend::Local { directory } => {
                let directory = directory
                    .canonicalize()
                    .map_err(Error::local(directory.clone()))?;
                let base = Path::from_absolute_path(&directory)
                    .map_err(|error| Error::InvalidConfig(error.to_string()))?;
                Ok(OpenedBackend {
                    store: Arc::new(LocalFileSystem::new()),
                    root_url: parse_url("file:///")?,
                    base: base.parts().chain(prefix.parts()).collect(),
                    address: String::new(),
                    directory: Some(directory),
                })
            }
            Backend::S3(s3) => {
                let ResolvedS3 { builder, address } = s3.resolve()?;
                Ok(OpenedBackend {
                    store: Arc::new(builder.build()?),
                    root_url: parse_url(&format!("s3://{}/", s3.bucket))?,
                    base: prefix,
                    address,
                    directory: None,
                })
            }
        }
    }
}

fn parse_prefix(prefix: &str) -> Result<Path> {
    Path::parse(prefix)
        .map_err(|error| Error::InvalidConfig(format!("root_prefix `{prefix}`: {error}")))
}

fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).map_err(|error| Error::InvalidConfig(format!("`{url}`: {error}")))
}

/// The areas below the root prefix.
#[derive(Clone, Debug)]
pub struct Layout {
    base: Path,
}

impl Layout {
    pub(crate) fn new(base: Path) -> Self {
        Self { base }
    }

    fn join(&self, parts: &[&str]) -> Path {
        let parts = parts.iter().map(|part| PathPart::from(*part));
        self.base.parts().chain(parts).collect()
    }

    /// The prefix of all tables.
    pub fn tables(&self) -> Path {
        self.join(&["tables"])
    }

    /// The root of one Delta table.
    pub fn table(&self, stream: &LogicalStreamId) -> Path {
        self.join(&["tables", &stream.to_string()])
    }

    /// The prefix of all descriptors.
    pub fn catalog(&self) -> Path {
        self.join(&["catalog"])
    }

    /// The prefix of the descriptors of one family. A family is one path
    /// segment: separators in its name are escaped.
    pub fn catalog_family(&self, family: &str) -> Path {
        self.join(&["catalog", family])
    }

    /// The descriptor of one dataset.
    pub fn descriptor(&self, family: &str, stream: &LogicalStreamId) -> Path {
        self.join(&["catalog", family, &format!("{stream}.json")])
    }

    /// The prefix of the external objects of one dataset.
    pub fn artifacts(&self, stream: &LogicalStreamId) -> Path {
        self.join(&["artifacts", &stream.to_string()])
    }

    /// The leases of one table.
    pub fn leases(&self, stream: &LogicalStreamId) -> Path {
        self.join(&["leases", &stream.to_string()])
    }

    /// One lease of a table.
    pub(crate) fn lease(&self, stream: &LogicalStreamId, kind: &str, id: &str) -> Path {
        self.join(&["leases", &stream.to_string(), kind, &format!("{id}.json")])
    }

    /// Where a store proves that it supports conditional writes.
    pub(crate) fn probe(&self, name: &str) -> Path {
        self.join(&["probes", name])
    }
}

#[cfg(test)]
mod tests {
    use object_store::aws::AmazonS3ConfigKey as Key;
    use perper_core::identity::Digest;

    use super::*;

    fn sample() -> S3Config {
        S3Config {
            endpoint: Some("https://s3.one.provider.example".into()),
            credentials: Credentials::Static {
                access_key_id: "id".into(),
                secret_access_key: "very-secret".into(),
                session_token: None,
            },
            ..S3Config::new("history", "one")
        }
    }

    /// Another shell, another tool and another service left their settings.
    fn conflicting() -> BTreeMap<String, String> {
        [
            ("AWS_ACCESS_KEY_ID", "from-env"),
            ("AWS_SECRET_ACCESS_KEY", "secret-from-env"),
            ("AWS_ENDPOINT", "https://generic.example"),
            ("AWS_ENDPOINT_URL", "https://url.example"),
            ("AWS_CHECKSUM_ALGORITHM", "sha256"),
            ("AWS_BUCKET", "other-bucket"),
            ("AWS_REGION", "other-region"),
            ("AWS_DEFAULT_REGION", "default-region"),
            ("AWS_CONDITIONAL_PUT", "disabled"),
            ("AWS_VIRTUAL_HOSTED_STYLE_REQUEST", "true"),
            ("AWS_S3_EXPRESS", "true"),
            ("AWS_ALLOW_HTTP", "true"),
            ("AWS_REQUEST_PAYER", "true"),
            ("AWS_PAGER", "less"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into()
    }

    #[test]
    fn the_environment_supplies_credentials_and_never_overrides_the_configuration() {
        let config = S3Config {
            credentials: Credentials::Environment,
            ..sample()
        };
        let resolved = config.resolve_with(&conflicting()).unwrap();
        let value = |key| resolved.builder.get_config_value(&key);
        assert_eq!(value(Key::AccessKeyId).as_deref(), Some("from-env"));
        assert_eq!(value(Key::RequestPayer).as_deref(), Some("true"));
        assert_eq!(value(Key::Bucket).as_deref(), Some("history"));
        assert_eq!(value(Key::Region).as_deref(), Some("one"));
        assert_eq!(value(Key::S3Endpoint), None);
        assert_eq!(value(Key::Checksum), None, "WhenRequired sends none");
        assert_eq!(value(Key::ConditionalPut).as_deref(), Some("etag"));
        assert_eq!(
            value(Key::VirtualHostedStyleRequest).as_deref(),
            Some("false")
        );
        let allow_http = Key::Client(ClientConfigKey::AllowHttp);
        assert_eq!(value(allow_http).as_deref(), Some("false"));
        assert_eq!(value(Key::Endpoint), config.endpoint);
        assert_eq!(
            resolved.address,
            "path-style https://s3.one.provider.example"
        );
    }

    #[test]
    fn s3_express_in_the_environment_changes_neither_the_client_nor_the_cache_key() {
        let config = S3Config {
            credentials: Credentials::Environment,
            ..sample()
        };
        let plain = config.resolve_with(&BTreeMap::new()).unwrap();
        for name in ["AWS_S3_EXPRESS", "aws_s3_express", "S3_EXPRESS"] {
            let variables = BTreeMap::from([(name.to_owned(), "true".to_owned())]);
            let resolved = config.resolve_with(&variables).unwrap();
            let express = resolved.builder.get_config_value(&Key::S3Express);
            assert_eq!(express.as_deref(), Some("false"), "{name}");
            assert_eq!(resolved.address, plain.address);
        }
    }

    #[test]
    fn addressing_styles_never_share_a_cache_key() {
        for endpoint in [sample().endpoint, None] {
            let address = |virtual_hosted_style| {
                let config = S3Config {
                    endpoint: endpoint.clone(),
                    virtual_hosted_style,
                    ..sample()
                };
                let backend = StorageConfig {
                    backend: Backend::S3(config),
                    root_prefix: "history".into(),
                    access_scope: "team".into(),
                    cache_dir: PathBuf::new(),
                    cache_max_bytes: None,
                    lease_ttl: DEFAULT_LEASE_TTL,
                };
                let opened = backend.open_backend().unwrap();
                (opened.store_root(), opened.root_url)
            };
            let (by_path, by_host) = (address(false), address(true));
            assert_eq!(by_path.1, by_host.1, "the same bucket name");
            assert_ne!(by_path.0, by_host.0);
        }
    }

    #[test]
    fn the_client_and_the_cache_key_use_the_same_endpoint() {
        let config = S3Config {
            credentials: Credentials::Environment,
            endpoint: None,
            ..sample()
        };
        let check = |variables: &BTreeMap<String, String>, expected: &str| {
            let resolved = config.resolve_with(variables).unwrap();
            let client = resolved.builder.get_config_value(&Key::Endpoint);
            assert_eq!(client.as_deref(), Some(expected));
            assert_eq!(resolved.address, format!("path-style {expected}"));
        };
        let mut variables = conflicting();
        check(&variables, "https://url.example");
        variables.insert("AWS_ENDPOINT_URL_S3".into(), "https://s3.example".into());
        check(&variables, "https://s3.example");

        // An endpoint from a variable obeys the same rules.
        variables.insert("AWS_ENDPOINT_URL_S3".into(), "http://plain.example".into());
        let plain = config.resolve_with(&variables);
        assert!(matches!(plain, Err(Error::InvalidConfig(_))));

        // Explicit credentials ignore the environment altogether.
        let explicit = S3Config {
            endpoint: None,
            ..sample()
        };
        let resolved = explicit.resolve_with(&variables).unwrap();
        assert_eq!(resolved.builder.get_config_value(&Key::Endpoint), None);
        assert_eq!(resolved.address, "path-style aws:one");
    }

    #[test]
    fn every_s3_option_reaches_the_client() {
        let builder = sample().resolve().unwrap().builder;
        let value = |key| builder.get_config_value(&key);
        assert_eq!(value(Key::Bucket).as_deref(), Some("history"));
        assert_eq!(value(Key::Region).as_deref(), Some("one"));
        assert_eq!(
            value(Key::Endpoint).as_deref(),
            Some("https://s3.one.provider.example")
        );
        assert_eq!(value(Key::ConditionalPut).as_deref(), Some("etag"));
        assert_eq!(value(Key::Checksum), None);

        let builder = S3Config {
            checksum_mode: ChecksumMode::Sha256,
            conditional_put: ConditionalPut::Unsupported,
            ..sample()
        }
        .resolve()
        .unwrap()
        .builder;
        let value = |key| builder.get_config_value(&key);
        assert_eq!(value(Key::Checksum).as_deref(), Some("sha256"));
        assert_eq!(value(Key::ConditionalPut).as_deref(), Some("disabled"));
    }

    #[test]
    fn invalid_endpoints_are_rejected_and_secrets_stay_hidden() {
        let http = S3Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            ..sample()
        };
        assert!(matches!(http.resolve(), Err(Error::InvalidConfig(_))));
        assert!(
            S3Config {
                allow_http: true,
                ..http
            }
            .resolve()
            .is_ok()
        );
        assert!(
            S3Config {
                region: String::new(),
                ..sample()
            }
            .resolve()
            .is_err()
        );
        assert!(!format!("{:?}", sample()).contains("very-secret"));
    }

    #[test]
    fn an_endpoint_with_a_secret_is_refused_and_not_repeated() {
        for endpoint in [
            "https://user@s3.example",
            "https://user:hidden@s3.example",
            "https://:hidden@s3.example",
            "https://s3.example?token=hidden",
            "https://s3.example/path?hidden",
            "https://s3.example#hidden",
            "http://user:hidden@s3.example",
            "user:hidden@s3.example",
            "//user:hidden@s3.example",
            "https://user:hidden@s3.example:port",
        ] {
            let configured = S3Config {
                endpoint: Some(endpoint.into()),
                ..sample()
            };
            let from_environment = S3Config {
                credentials: Credentials::Environment,
                endpoint: None,
                ..sample()
            };
            let variables = BTreeMap::from([("AWS_ENDPOINT_URL".to_owned(), endpoint.to_owned())]);
            for error in [
                configured.resolve_with(&BTreeMap::new()).unwrap_err(),
                from_environment.resolve_with(&variables).unwrap_err(),
            ] {
                assert!(matches!(error, Error::InvalidConfig(_)));
                for shown in [error.to_string(), format!("{error:?}")] {
                    for part in ["user:", "user@", "hidden", "s3.example"] {
                        assert!(!shown.contains(part), "{endpoint}: {shown}");
                    }
                }
            }
        }
    }

    #[test]
    fn other_endpoints_name_the_storage_exactly_as_they_are_written() {
        for endpoint in [
            "https://s3.example",
            "https://s3.example/",
            "https://S3.Example:443",
            "https://s3.example:9000/below/a/path",
            "https://[::1]:9000",
        ] {
            let config = S3Config {
                endpoint: Some(endpoint.into()),
                ..sample()
            };
            let resolved = config.resolve_with(&BTreeMap::new()).unwrap();
            assert_eq!(resolved.address, format!("path-style {endpoint}"));
        }
    }

    #[test]
    fn areas_do_not_overlap_and_a_family_is_one_segment() {
        let layout = Layout::new(Path::from("root/data"));
        let stream = LogicalStreamId(Digest::from_bytes([1; 32]));
        let areas = [
            layout.table(&stream),
            layout.artifacts(&stream),
            layout.leases(&stream),
            layout.descriptor("a/../b", &stream),
        ];
        for (index, area) in areas.iter().enumerate() {
            for other in areas.iter().skip(index + 1) {
                assert!(!area.prefix_matches(other) && !other.prefix_matches(area));
            }
        }
        assert_eq!(areas[3].parts().count(), 5);
    }
}
