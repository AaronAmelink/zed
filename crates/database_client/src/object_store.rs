use anyhow::{Context as _, Result, anyhow, bail};
use aws_config::{BehaviorVersion, Region};
use aws_sdk_s3::{Client, error::ProvideErrorMetadata};

use crate::{ConnectionConfig, ExplorerNode, NodeKind, ObjectPreview};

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

fn service_error<E>(error: E) -> anyhow::Error
where
    E: std::error::Error + ProvideErrorMetadata + Send + Sync + 'static,
{
    match (error.code(), error.message()) {
        (Some(code), Some(message)) => anyhow!("{message} ({code})"),
        (Some(code), None) => anyhow!("{code}"),
        // The request never got a response, so the reason is in the sources of the error.
        _ => error.into(),
    }
}

impl ObjectStoreClient {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let mut loader = aws_config::defaults(BehaviorVersion::latest());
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
            Some(root) => client.children(std::slice::from_ref(&root.bucket)).await?,
            None => client.children(&[]).await?,
        };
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
