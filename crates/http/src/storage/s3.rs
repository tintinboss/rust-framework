use super::bucket::{Bucket, Head, ListPage, Object, Range, backend, invalid_response};
use super::disk::PutOptions;
use super::{Metadata, error};
use crate::Result;
use crate::config::filesystems::S3Disk;
use aws_sdk_s3::{
    Client,
    config::{Credentials, Region},
    primitives::{ByteStream as AwsStream, DateTime},
    types::{CompletedMultipartUpload, CompletedPart},
};
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use bytes::Bytes;
use std::{sync::Arc, time::SystemTime};

#[derive(Clone)]
pub(crate) struct S3 {
    pub config: S3Disk,
    client: Arc<tokio::sync::OnceCell<Client>>,
}

impl S3 {
    pub fn new(config: S3Disk) -> Self {
        Self {
            config,
            client: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    pub fn public_url(&self) -> Result<String> {
        if let Some(url) = &self.config.public_url {
            return Ok(url.clone());
        }
        let Some(endpoint) = &self.config.endpoint else {
            let (bucket, region) = (&self.config.bucket, &self.config.region);
            return Ok(if self.config.path_style {
                format!("https://s3.{region}.amazonaws.com/{bucket}")
            } else {
                format!("https://{bucket}.s3.{region}.amazonaws.com")
            });
        };
        if self.config.path_style {
            return Ok(format!("{}/{}", endpoint.trim_end_matches('/'), self.config.bucket));
        }
        let mut url = url::Url::parse(endpoint).expect("validated S3 endpoint");
        let host = format!("{}.{}", self.config.bucket, url.host_str().expect("validated S3 host"));
        url.set_host(Some(&host)).map_err(|error| {
            error::config(format!(
                "the S3 bucket `{}` can't be a host name: {error}",
                self.config.bucket
            ))
        })?;
        Ok(url.to_string().trim_end_matches('/').to_owned())
    }

    /// The object key a disk-relative path has in the bucket: the path itself when the disk has no
    /// root, `root/path` when it has one — Laravel's `root` on an `s3` disk.
    fn key(&self, path: &str) -> String {
        let root = self.config.root.trim_matches('/');
        let path = path.trim_start_matches('/');
        if root.is_empty() {
            path.to_owned()
        } else if path.is_empty() {
            root.to_owned()
        } else {
            format!("{root}/{path}")
        }
    }

    /// The disk-relative path behind an object key, the inverse of [`key`](Self::key), so a listing
    /// answers the paths the caller asked about rather than the root's.
    fn path(&self, key: &str) -> String {
        let root = self.config.root.trim_matches('/');
        if root.is_empty() {
            return key.to_owned();
        }
        match key.strip_prefix(root).and_then(|rest| rest.strip_prefix('/')) {
            Some(rest) => rest.to_owned(),
            None => key.to_owned(),
        }
    }

    /// The disk's root, trimmed of the slashes a configuration entry may carry.
    pub(crate) fn root(&self) -> &str {
        self.config.root.trim_matches('/')
    }

    async fn client(&self) -> &Client {
        self.client
            .get_or_init(|| async {
                let mut config = aws_config::defaults(aws_config::BehaviorVersion::latest())
                    .http_client(
                        aws_smithy_http_client::Builder::new()
                            .tls_provider(Provider::Rustls(CryptoMode::Ring))
                            .build_https(),
                    )
                    .region(Region::new(self.config.region.clone()));
                if let Some(credentials) = &self.config.credentials {
                    config = config.credentials_provider(Credentials::new(
                        &credentials.access_key,
                        &credentials.secret_key,
                        credentials.session_token.clone(),
                        None,
                        "storage-config",
                    ));
                }
                let config = config.load().await;
                let mut config = aws_sdk_s3::config::Builder::from(&config).force_path_style(self.config.path_style);
                if let Some(endpoint) = &self.config.endpoint {
                    config = config.endpoint_url(endpoint);
                }
                Client::from_conf(config.build())
            })
            .await
    }

    /// Writes an object with the per-file metadata a caller gave, `Content-Type` and
    /// `Cache-Control`. Without a content type the object's is guessed from its key, as an
    /// unoptioned write does.
    pub async fn put_with(&self, path: &str, body: Bytes, options: &PutOptions) -> Result<()> {
        self.client()
            .await
            .put_object()
            .bucket(&self.config.bucket)
            .key(self.key(path))
            .set_content_type(options.content_type.clone().or_else(|| content_type(path)))
            .set_cache_control(options.cache_control.clone())
            .body(AwsStream::from(body))
            .send()
            .await
            .map_err(backend)?;
        Ok(())
    }

    pub async fn copy_from(&self, source: &Self, path: &str, destination: &str) -> Result<bool> {
        if self.config.endpoint != source.config.endpoint || self.config.region != source.config.region {
            return Ok(false);
        }
        if source.metadata(path).await?.size > 5 * 1024 * 1024 * 1024 {
            return Ok(false);
        }
        let key = source
            .key(path)
            .split('/')
            .map(crate::routing::url::encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        let result = self
            .client()
            .await
            .copy_object()
            .bucket(&self.config.bucket)
            .key(self.key(destination))
            .copy_source(format!("{}/{key}", source.config.bucket))
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(error) => {
                use aws_sdk_s3::error::ProvideErrorMetadata;
                if error
                    .as_service_error()
                    .is_some_and(|error| matches!(error.code(), Some("AccessDenied" | "NotImplemented")))
                {
                    Ok(false)
                } else {
                    Err(backend(error))
                }
            }
        }
    }

    pub async fn presign(&self, path: &str, expires: SystemTime, upload: bool) -> Result<super::web::SignedRequest> {
        let duration = expires
            .duration_since(SystemTime::now())
            .map_err(|_| error::unsupported("S3 can't sign a URL whose expiration has passed"))?;
        let config = aws_sdk_s3::presigning::PresigningConfig::expires_in(duration).map_err(backend)?;
        let client = self.client().await;
        let key = self.key(path);
        let request = if upload {
            client
                .put_object()
                .bucket(&self.config.bucket)
                .key(&key)
                .presigned(config)
                .await
                .map_err(backend)?
        } else {
            client
                .get_object()
                .bucket(&self.config.bucket)
                .key(&key)
                .presigned(config)
                .await
                .map_err(backend)?
        };
        let mut headers = http::HeaderMap::new();
        for (name, value) in request.headers() {
            headers.insert(
                http::header::HeaderName::from_bytes(name.as_bytes()).map_err(backend)?,
                http::HeaderValue::from_str(value).map_err(backend)?,
            );
        }
        Ok(super::web::SignedRequest {
            url: request.uri().to_string(),
            method: if upload { http::Method::PUT } else { http::Method::GET },
            headers,
        })
    }
}

impl Bucket for S3 {
    async fn head(&self, path: &str) -> Result<Head> {
        let key = self.key(path);
        let output = self
            .client()
            .await
            .head_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
            .map_err(|e| {
                if e.as_service_error().is_some_and(|e| e.is_not_found()) {
                    error::not_found(path)
                } else {
                    backend(e)
                }
            })?;
        Ok(Head {
            metadata: metadata(output.content_length(), output.content_type(), output.last_modified()),
            etag: output.e_tag().map(str::to_owned),
        })
    }

    async fn get(&self, path: &str, range: Option<&Range>) -> Result<Object> {
        let key = self.key(path);
        let mut request = self.client().await.get_object().bucket(&self.config.bucket).key(&key);
        if let Some(range) = range {
            request = request.range(range.header()).if_match(&range.etag);
        }
        let output = request.send().await.map_err(|e| {
            if e.as_service_error().is_some_and(|e| e.is_no_such_key()) {
                error::not_found(path)
            } else {
                backend(e)
            }
        })?;
        let metadata = metadata(output.content_length(), output.content_type(), output.last_modified());
        let content_range = output.content_range().map(str::to_owned);
        let mut body = output.body;
        Ok(Object {
            metadata,
            content_range,
            stream: Box::pin(async_stream::try_stream! {
                while let Some(chunk) = body.next().await { yield chunk.map_err(backend)?; }
            }),
        })
    }

    async fn put(&self, path: &str, body: Bytes) -> Result<()> {
        self.put_with(path, body, &PutOptions::default()).await
    }

    async fn delete(&self, path: &str) -> Result<()> {
        self.client()
            .await
            .delete_object()
            .bucket(&self.config.bucket)
            .key(self.key(path))
            .send()
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn list_page(&self, prefix: &str, delimiter: bool, max_keys: u16, token: Option<&str>) -> Result<ListPage> {
        let mut request = self
            .client()
            .await
            .list_objects_v2()
            .bucket(&self.config.bucket)
            .prefix(self.key(prefix))
            .set_continuation_token(token.map(str::to_owned))
            .max_keys(i32::from(max_keys));
        if delimiter {
            request = request.delimiter("/");
        }
        let page = request.send().await.map_err(backend)?;
        Ok(ListPage {
            keys: page
                .contents()
                .iter()
                .filter_map(|object| object.key())
                .map(|key| self.path(key))
                .collect(),
            prefixes: page
                .common_prefixes()
                .iter()
                .filter_map(|prefix| prefix.prefix())
                .map(|prefix| self.path(prefix))
                .collect(),
            token: page.next_continuation_token().map(str::to_owned),
        })
    }

    async fn start_upload(&self, path: &str) -> Result<String> {
        let key = self.key(path);
        let output = self
            .client()
            .await
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&key)
            .set_content_type(content_type(path))
            .send()
            .await
            .map_err(backend)?;
        output
            .upload_id()
            .map(str::to_owned)
            .ok_or_else(|| invalid_response("didn't return a multipart upload ID"))
    }

    async fn upload_part(&self, path: &str, id: &str, number: usize, body: Bytes) -> Result<String> {
        let key = self.key(path);
        let output = self
            .client()
            .await
            .upload_part()
            .bucket(&self.config.bucket)
            .key(&key)
            .upload_id(id)
            .part_number(part_number(number))
            .body(AwsStream::from(body))
            .send()
            .await
            .map_err(backend)?;
        output
            .e_tag()
            .map(str::to_owned)
            .ok_or_else(|| invalid_response("didn't return a part ETag"))
    }

    async fn complete_upload(&self, path: &str, id: &str, etags: &[String]) -> Result<()> {
        let key = self.key(path);
        let parts = etags
            .iter()
            .enumerate()
            .map(|(index, etag)| {
                CompletedPart::builder()
                    .part_number(part_number(index + 1))
                    .e_tag(etag)
                    .build()
            })
            .collect();
        self.client()
            .await
            .complete_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&key)
            .upload_id(id)
            .multipart_upload(CompletedMultipartUpload::builder().set_parts(Some(parts)).build())
            .send()
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn abort_upload(&self, path: &str, id: &str) -> Result<()> {
        let key = self.key(path);
        self.client()
            .await
            .abort_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&key)
            .upload_id(id)
            .send()
            .await
            .map_err(backend)?;
        Ok(())
    }
}

fn metadata(length: Option<i64>, content_type: Option<&str>, last_modified: Option<&DateTime>) -> Metadata {
    Metadata {
        size: length.unwrap_or(0).max(0) as u64,
        content_type: content_type.map(str::to_owned),
        last_modified: last_modified.and_then(|time| SystemTime::try_from(*time).ok()),
    }
}

fn content_type(key: &str) -> Option<String> {
    mime_guess::from_path(key).first_raw().map(str::to_owned)
}

/// A part's number, which [`Bucket::write`] keeps within 10,000.
fn part_number(number: usize) -> i32 {
    i32::try_from(number).expect("a multipart upload has at most 10,000 parts")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rooted(root: &str) -> S3 {
        S3::new(S3Disk::new("reports", "us-east-1").root(root))
    }

    #[test]
    fn a_root_prefixes_every_key_and_a_listing_strips_it_back_off() {
        let disk = rooted("/files/uploads/");
        assert_eq!(disk.root(), "files/uploads");
        assert_eq!(disk.key("reports/monthly.csv"), "files/uploads/reports/monthly.csv");
        assert_eq!(disk.path("files/uploads/reports/monthly.csv"), "reports/monthly.csv");

        // The root itself is listable, and a key outside it is left alone rather than mangled.
        assert_eq!(disk.key(""), "files/uploads");
        assert_eq!(disk.path("files/other.csv"), "files/other.csv");
    }

    #[test]
    fn a_disk_without_a_root_is_the_bucket_root_as_before() {
        let disk = rooted("");
        assert_eq!(disk.key("reports/monthly.csv"), "reports/monthly.csv");
        assert_eq!(disk.path("reports/monthly.csv"), "reports/monthly.csv");
    }
}
