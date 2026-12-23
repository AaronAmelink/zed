use std::fmt;

use anyhow::{Context as _, Result, anyhow, bail};
use aws_config::{BehaviorVersion, Region};
use aws_credential_types::Credentials;
use aws_sdk_s3::{Client, error::ProvideErrorMetadata};

use crate::{ConnectError, ConnectionConfig, ExplorerNode, NodeKind, ObjectPreview};

const MAX_PREVIEW_BYTES: usize = 1024 * 1024;
const FALLBACK_REGION: &str = "us-east-1";

#[derive(Clone)]
pub struct ObjectStoreClient {
    client: Client,
    root: Option<BucketRoot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BucketRoot {
    bucket: String,
    /// Empty, or ends with a slash.
    prefix: String,
}

impl BucketRoot {
    fn parse(url: &str) -> Option<Self> {
        let location = url.strip_prefix("s3://")?;
        let (bucket, prefix) = location.split_once('/').unwrap_or((location, ""));
        if bucket.is_empty() {
            return None;
        }
        let prefix = prefix.trim_matches('/');
        Some(Self {
            bucket: bucket.to_string(),
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
        })
    }
}

/// The `s3://` address of the bucket, folder or object at `path` in the tree of the connection
/// whose url is `connection_url`.
pub fn object_url(connection_url: &str, path: &[String]) -> Option<String> {
    let (bucket, segments) = path.split_first()?;
    let prefix = BucketRoot::parse(connection_url).map_or_else(String::new, |root| root.prefix);
    let prefix = if segments.is_empty() { "" } else { &prefix };
    Some(format!("s3://{bucket}/{prefix}{}", segments.concat()))
}

/// An error that the server answered with.
#[derive(Debug)]
struct ServiceError {
    code: String,
    message: Option<String>,
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.message {
            Some(message) => write!(formatter, "{message} ({})", self.code),
            None => formatter.write_str(&self.code),
        }
    }
}

impl std::error::Error for ServiceError {}

fn connect_error(error: anyhow::Error) -> ConnectError {
    let are_credentials_rejected = error.downcast_ref::<ServiceError>().is_some_and(|error| {
        matches!(
            error.code.as_str(),
            "InvalidAccessKeyId" | "SignatureDoesNotMatch" | "InvalidToken" | "ExpiredToken"
        )
    });
    if are_credentials_rejected {
        ConnectError::Authentication(error)
    } else {
        ConnectError::Other(error)
    }
}

/// The credentials to use instead of the default AWS chain, if the connection has an access key.
fn static_credentials(
    config: &ConnectionConfig,
    secret_access_key: Option<String>,
) -> Result<Option<Credentials>, ConnectError> {
    let Some(access_key_id) = &config.access_key_id else {
        return Ok(None);
    };
    let secret_access_key = secret_access_key
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| {
            ConnectError::Authentication(anyhow!("this connection needs its secret access key"))
        })?;
    Ok(Some(Credentials::new(
        access_key_id,
        secret_access_key,
        None,
        None,
        "databases.json",
    )))
}

fn service_error<E>(error: E) -> anyhow::Error
where
    E: std::error::Error + ProvideErrorMetadata + Send + Sync + 'static,
{
    match error.code() {
        Some(code) => anyhow::Error::new(ServiceError {
            code: code.to_string(),
            message: error.message().map(str::to_string),
        }),
        // The request never got a response, so the reason is in the sources of the error.
        None => error.into(),
    }
}

impl ObjectStoreClient {
    pub async fn connect(
        config: &ConnectionConfig,
        secret_access_key: Option<String>,
    ) -> Result<Self, ConnectError> {
        let credentials = static_credentials(config, secret_access_key)?;
        let mut loader = aws_config::defaults(BehaviorVersion::latest());
        if let Some(credentials) = credentials {
            loader = loader.credentials_provider(credentials);
        }
        if let Some(profile) = &config.profile {
            loader = loader.profile_name(profile);
        }
        if let Some(region) = &config.region {
            loader = loader.region(Region::new(region.clone()));
        }
        if let Some(endpoint) = &config.endpoint {
            loader = loader.endpoint_url(endpoint);
        }
        let shared_config = loader.load().await;
        let mut builder = aws_sdk_s3::config::Builder::from(&shared_config)
            // Most S3-compatible services don't support bucket subdomains.
            .force_path_style(config.endpoint.is_some());
        if shared_config.region().is_none() {
            builder = builder.region(Region::new(FALLBACK_REGION));
        }
        let client = Self {
            client: Client::from_conf(builder.build()),
            root: BucketRoot::parse(&config.url),
        };
        match &client.root {
            Some(root) => client.children(std::slice::from_ref(&root.bucket)).await,
            None => client.children(&[]).await,
        }
        .map_err(connect_error)?;
        Ok(client)
    }

    fn key(&self, segments: &[String]) -> String {
        let prefix = self.root.as_ref().map_or("", |root| root.prefix.as_str());
        format!("{prefix}{}", segments.concat())
    }

    pub async fn children(&self, path: &[String]) -> Result<Vec<ExplorerNode>> {
        let Some((bucket, segments)) = path.split_first() else {
            return self.buckets().await;
        };
        let prefix = self.key(segments);
        let output = self
            .client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(&prefix)
            .delimiter("/")
            .send()
            .await
            .map_err(service_error)?;

        let folders = output
            .common_prefixes()
            .iter()
            .filter_map(|folder| folder.prefix()?.strip_prefix(&prefix))
            .map(|name| ExplorerNode::new(name, NodeKind::Folder));
        let objects = output.contents().iter().filter_map(|object| {
            let name = object.key()?.strip_prefix(&prefix)?;
            // Some tools create an empty object to stand for the folder itself.
            (!name.is_empty()).then(|| {
                ExplorerNode::new(name, NodeKind::Object)
                    .with_detail(object.size().map(format_size))
            })
        });
        let mut nodes = folders.chain(objects).collect::<Vec<_>>();
        if output.is_truncated() == Some(true) {
            nodes.push(ExplorerNode::new(
                format!("Only the first {} entries are shown", nodes.len()),
                NodeKind::Notice,
            ));
        }
        Ok(nodes)
    }

    async fn buckets(&self) -> Result<Vec<ExplorerNode>> {
        if let Some(root) = &self.root {
            return Ok(vec![ExplorerNode::new(&root.bucket, NodeKind::Bucket)]);
        }
        let output = self
            .client
            .list_buckets()
            .send()
            .await
            .map_err(service_error)?;
        Ok(output
            .buckets()
            .iter()
            .filter_map(|bucket| Some(ExplorerNode::new(bucket.name()?, NodeKind::Bucket)))
            .collect())
    }

    pub async fn read_object(&self, path: &[String]) -> Result<ObjectPreview> {
        let Some((bucket, segments)) = path.split_first() else {
            bail!("no object selected");
        };
        let mut object = self
            .client
            .get_object()
            .bucket(bucket)
            .key(self.key(segments))
            .send()
            .await
            .map_err(service_error)?;

        let mut bytes = Vec::new();
        while bytes.len() <= MAX_PREVIEW_BYTES
            && let Some(chunk) = object.body.next().await
        {
            bytes.extend_from_slice(&chunk.context("reading the object")?);
        }
        let truncated = bytes.len() > MAX_PREVIEW_BYTES;
        bytes.truncate(MAX_PREVIEW_BYTES);
        Ok(ObjectPreview {
            text: preview_text(bytes, truncated)?,
            truncated,
        })
    }
}

fn preview_text(mut bytes: Vec<u8>, truncated: bool) -> Result<String> {
    if truncated
        && let Err(error) = std::str::from_utf8(&bytes)
        && error.error_len().is_none()
    {
        // The cut fell inside a multi-byte character.
        bytes.truncate(error.valid_up_to());
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .context("only text objects can be opened")
}

fn format_size(bytes: i64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024. && unit + 1 < UNITS.len() {
        size /= 1024.;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_object_url() {
        let path = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        for (url, names, expected) in [
            ("s3://", &["logs"][..], "s3://logs/"),
            ("s3://", &["logs", "2026/", "a.txt"], "s3://logs/2026/a.txt"),
            ("s3://logs/app/", &["logs"], "s3://logs/"),
            ("s3://logs/app", &["logs", "a.txt"], "s3://logs/app/a.txt"),
        ] {
            assert_eq!(object_url(url, &path(names)).as_deref(), Some(expected));
        }
        assert_eq!(object_url("s3://", &[]), None);
    }

    #[test]
    fn test_parse_bucket_root() {
        assert_eq!(BucketRoot::parse("s3://"), None);
        assert_eq!(
            BucketRoot::parse("s3://logs"),
            Some(BucketRoot {
                bucket: "logs".into(),
                prefix: String::new()
            })
        );
        assert_eq!(
            BucketRoot::parse("s3://logs/app/2026/"),
            Some(BucketRoot {
                bucket: "logs".into(),
                prefix: "app/2026/".into()
            })
        );
    }

    #[test]
    fn test_rejected_credentials_are_authentication_errors() {
        let error = |code: &str| {
            connect_error(anyhow::Error::new(ServiceError {
                code: code.into(),
                message: Some("refused".into()),
            }))
        };
        for code in [
            "InvalidAccessKeyId",
            "SignatureDoesNotMatch",
            "InvalidToken",
            "ExpiredToken",
        ] {
            assert!(
                matches!(error(code), ConnectError::Authentication(_)),
                "{code}"
            );
        }
        for code in ["AccessDenied", "NoSuchBucket"] {
            assert!(matches!(error(code), ConnectError::Other(_)), "{code}");
        }
        assert_eq!(error("AccessDenied").to_string(), "refused (AccessDenied)");
        assert!(matches!(
            connect_error(anyhow!("InvalidAccessKeyId")),
            ConnectError::Other(_)
        ));
    }

    #[test]
    fn test_access_key_needs_its_secret() {
        let file = crate::ConnectionsFile::parse(
            r#"{ "connections": [
                { "name": "a", "url": "s3://bucket", "access_key_id": "AKIAEXAMPLE" },
                { "name": "b", "url": "s3://bucket" }
            ] }"#,
        )
        .unwrap();
        let [with_key, without_key] = file.connections.as_slice() else {
            panic!("expected two connections");
        };
        for secret in [None, Some(String::new())] {
            let Err(ConnectError::Authentication(error)) = static_credentials(with_key, secret)
            else {
                panic!("the missing secret should be an authentication error");
            };
            assert_eq!(
                error.to_string(),
                "this connection needs its secret access key"
            );
        }
        let credentials = static_credentials(with_key, Some("secret".into()))
            .ok()
            .flatten()
            .expect("there should be static credentials");
        assert_eq!(credentials.access_key_id(), "AKIAEXAMPLE");
        assert_eq!(credentials.secret_access_key(), "secret");
        assert!(!format!("{credentials:?}").contains("\"secret\""));
        assert!(matches!(
            static_credentials(without_key, Some("secret".into())),
            Ok(None)
        ));
    }

    #[test]
    fn test_preview_text() {
        let cut_character = "aé".as_bytes()[..2].to_vec();
        assert_eq!(preview_text(cut_character.clone(), true).unwrap(), "a");
        assert!(preview_text(cut_character, false).is_err());
        assert!(preview_text(vec![b'a', 0], false).is_err());
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
    }
}
