//! The `filesystems` configuration section, which holds the named local, S3, Laravel Cloud, and
//! read-through disks.

use super::Env;
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf, str::FromStr};

/// File storage: the default disk and the named disks.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `FILESYSTEM_DISK` | `local` |
/// | `disks` | | `local`, `public`, and `s3`, described below, plus each bucket on Laravel Cloud |
///
/// The `local` disk stores files in `storage/app/private` and serves them from
/// `/storage/private/local` to signed URLs only. The `public` disk stores files in
/// `storage/app/public` and serves them to anyone from `/storage`. [`S3Disk::from_env`] reads the
/// `s3` disk.
///
/// Laravel Cloud sets `LARAVEL_CLOUD_DISK_CONFIG` for an environment with attached Object Storage
/// buckets. When that variable is set, each bucket becomes a [`LaravelCloudDisk`] under the disk
/// name chosen in Laravel Cloud, replacing any disk with that name, and the bucket marked as the
/// default disk becomes `default`.
///
/// Neither reading the configuration nor looking up a disk contacts S3 or Laravel Cloud.
///
/// ```
/// use laravel::config::filesystems::{Filesystems, LocalDisk};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn filesystems(env: &Env) -> Filesystems {
///     let mut filesystems = Filesystems::from_env(env);
///
///     filesystems.add_disk("invoices", LocalDisk::new("storage/app/invoices"));
///
///     filesystems
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Filesystems {
    /// The name of the disk that the [`laravel::storage`](crate::storage) helpers use when you
    /// don't name one.
    pub default: String,
    /// The disks, keyed by name.
    pub disks: BTreeMap<String, DiskConfig>,
}

impl Default for Filesystems {
    fn default() -> Self {
        let mut config = Self {
            default: "local".into(),
            disks: BTreeMap::new(),
        };
        config.add_disk(
            "local",
            LocalDisk::new("storage/app/private").mount("/storage/private/local"),
        );
        config.add_disk(
            "public",
            LocalDisk::new("storage/app/public").mount("/storage").public(),
        );
        config
    }
}

impl Filesystems {
    /// Reads the section from the environment. The default disk comes from `FILESYSTEM_DISK`,
    /// [`S3Disk::from_env`] reads the `s3` disk, and `LARAVEL_CLOUD_DISK_CONFIG` adds Laravel
    /// Cloud's buckets.
    pub fn from_env(env: &Env) -> Self {
        let mut filesystems = Self {
            default: env.get("FILESYSTEM_DISK").unwrap_or_else(|| "local".into()),
            ..Self::default()
        };
        filesystems.add_disk("s3", S3Disk::from_env(env));
        if let Some(CloudDisks(disks)) = env.get("LARAVEL_CLOUD_DISK_CONFIG") {
            for disk in disks {
                if disk.is_default {
                    filesystems.default.clone_from(&disk.disk);
                }
                let mut config =
                    LaravelCloudDisk::new(disk.bucket, disk.endpoint, disk.access_key_id, disk.access_key_secret);
                config.region = disk.region.unwrap_or(config.region);
                config.public_url = disk.url.filter(|url| !url.is_empty());
                filesystems.add_disk(disk.disk, config);
            }
        }
        filesystems
    }

    /// Adds a named disk, replacing any disk with the same name.
    pub fn add_disk(&mut self, name: impl Into<String>, disk: impl Into<DiskConfig>) -> &mut Self {
        self.disks.insert(name.into(), disk.into());

        self
    }
}

/// Where a named disk stores its files.
#[derive(Debug, Clone)]
pub enum DiskConfig {
    /// Stores files in a directory on the server. Paths can't reach outside the disk's root.
    Local(LocalDisk),
    /// Stores files in an S3-compatible bucket. Needs the `s3` feature.
    S3(S3Disk),
    /// Stores files in a Laravel Cloud Object Storage bucket.
    LaravelCloud(LaravelCloudDisk),
    /// Stores files on a primary disk, and reads from a fallback disk for files that the primary
    /// doesn't have.
    ReadThrough(ReadThroughDisk),
}

/// A disk that stores files in a directory on the server.
///
/// A relative root resolves against the application's
/// [base path](crate::config::app::App::base_path). The application doesn't serve the files of a
/// disk without a mount over HTTP.
///
/// ```
/// use laravel::config::filesystems::LocalDisk;
///
/// let images = LocalDisk::new("storage/app/images").mount("/images").public();
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct LocalDisk {
    /// The directory that holds the disk's files.
    pub root: PathBuf,
    /// The URL path that the application serves the disk's files from, or `None` to not serve
    /// them.
    pub mount: Option<String>,
    /// Whether anyone may download the files from the mount. When `false`, only signed temporary
    /// URLs can download them.
    pub public: bool,
}

impl LocalDisk {
    /// Returns a private disk in `root`, without a mount.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            mount: None,
            public: false,
        }
    }
    /// Sets the URL path where the application serves the disk's files.
    ///
    /// Each mount needs its own path, and the path can't be `/`. The longest matching mount wins,
    /// so `/storage/private/local/invoice.pdf` belongs to a disk mounted at
    /// `/storage/private/local`, not to a disk mounted at `/storage`. Generating a URL that would
    /// point into another disk's mount fails. When an application route and a mount match the
    /// same path, the route wins.
    pub fn mount(mut self, mount: impl Into<String>) -> Self {
        self.mount = Some(mount.into());
        self
    }
    /// Lets anyone download the disk's files from its mount, without a signed URL.
    pub fn public(mut self) -> Self {
        self.public = true;
        self
    }
}

/// The credentials that an S3 or Laravel Cloud disk signs its requests with. The `Debug` output
/// never includes them.
///
/// An S3 disk without credentials uses the AWS SDK's default credential chain, such as an
/// instance role.
#[derive(Clone)]
pub struct S3Credentials {
    /// The access key ID, read from `AWS_ACCESS_KEY_ID`.
    pub access_key: String,
    /// The secret access key, read from `AWS_SECRET_ACCESS_KEY`.
    pub secret_key: String,
    /// The session token for temporary credentials, read from `AWS_SESSION_TOKEN`.
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("S3Credentials { .. }")
    }
}

/// A disk that stores files in an S3-compatible bucket.
///
/// The disk's requests send no ACL, so the bucket's policy decides who may download its files.
///
/// ```
/// use laravel::config::filesystems::S3Disk;
///
/// let documents = S3Disk::new("acme-documents", "eu-west-1")
///     .public_url("https://documents.example.com");
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct S3Disk {
    /// The bucket's name, read from `AWS_BUCKET`. Looking up the disk fails when the name is
    /// empty.
    pub bucket: String,
    /// The region that requests are signed for, read from `AWS_DEFAULT_REGION`.
    pub region: String,
    /// The endpoint of an S3-compatible service other than AWS, read from `AWS_ENDPOINT`.
    pub endpoint: Option<String>,
    /// Whether URLs put the bucket in the path instead of the host, read from
    /// `AWS_USE_PATH_STYLE_ENDPOINT`. Some S3-compatible services need path-style URLs.
    pub path_style: bool,
    /// The credentials to sign requests with, or `None` for the AWS SDK's default credential chain.
    pub credentials: Option<S3Credentials>,
    /// The base of the disk's public URLs, such as a CDN's URL, read from `AWS_URL`.
    pub public_url: Option<String>,
    /// The key prefix inside the bucket that the disk's paths are relative to, as Laravel's `root`
    /// on an `s3` disk. Empty means the bucket's root. Set in the disk's own configuration; there
    /// is no environment variable for it, as Laravel has none.
    pub root: String,
}

impl S3Disk {
    /// Reads the disk from the environment. Unless both an access key ID and a secret access key
    /// are set, the disk uses the AWS SDK's default credential chain.
    ///
    /// `from_env` reads `AWS_BUCKET`, `AWS_DEFAULT_REGION`, `AWS_ENDPOINT`, `AWS_URL`,
    /// `AWS_USE_PATH_STYLE_ENDPOINT`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and
    /// `AWS_SESSION_TOKEN`. The region defaults to `us-east-1`. Looking up the disk fails when the
    /// bucket name is empty.
    pub fn from_env(env: &Env) -> Self {
        let mut disk = Self::new(
            env.get::<String>("AWS_BUCKET").unwrap_or_default(),
            env.get::<String>("AWS_DEFAULT_REGION")
                .unwrap_or_else(|| "us-east-1".into()),
        );
        disk.endpoint = env.get("AWS_ENDPOINT");
        disk.public_url = env.get("AWS_URL");
        disk.path_style = env.get("AWS_USE_PATH_STYLE_ENDPOINT").unwrap_or(false);
        if let (Some(access_key), Some(secret_key)) = (env.get("AWS_ACCESS_KEY_ID"), env.get("AWS_SECRET_ACCESS_KEY")) {
            disk.credentials = Some(S3Credentials {
                access_key,
                secret_key,
                session_token: env.get("AWS_SESSION_TOKEN"),
            });
        }
        disk
    }

    /// Returns a disk for the given bucket and region, without reading the environment.
    pub fn new(bucket: impl Into<String>, region: impl Into<String>) -> Self {
        Self {
            bucket: bucket.into(),
            region: region.into(),
            endpoint: None,
            path_style: false,
            credentials: None,
            public_url: None,
            root: String::new(),
        }
    }

    /// Stores the disk's files under `root` in the bucket instead of at its root, as Laravel's
    /// `root` does for an `s3` disk: `reports/monthly.csv` reads `root/reports/monthly.csv`.
    pub fn root(mut self, root: impl Into<String>) -> Self {
        self.root = root.into();
        self
    }

    /// Sends requests to another S3-compatible endpoint, such as Cloudflare R2 or MinIO.
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Puts the bucket name in the URL path instead of the host, as MinIO and some other
    /// S3-compatible services require.
    pub fn path_style(mut self) -> Self {
        self.path_style = true;
        self
    }

    /// Signs requests with the given access key instead of the AWS SDK's default credential
    /// chain.
    pub fn credentials(mut self, access_key: impl Into<String>, secret_key: impl Into<String>) -> Self {
        self.credentials = Some(S3Credentials {
            access_key: access_key.into(),
            secret_key: secret_key.into(),
            session_token: None,
        });
        self
    }

    /// Sets the base URL for public file URLs, such as a CDN domain.
    pub fn public_url(mut self, url: impl Into<String>) -> Self {
        self.public_url = Some(url.into());
        self
    }
}

/// A disk that stores files in a Laravel Cloud Object Storage bucket.
///
/// On Laravel Cloud, [`Filesystems::from_env`] adds a disk for each bucket attached to the
/// environment, so applications rarely build one. To reach a bucket from elsewhere, such as your
/// own machine, copy the bucket's name, endpoint, and access key from the Laravel Cloud dashboard.
/// A public bucket's files are served from the public URL that Laravel Cloud shows for it, and a
/// private bucket's files only through temporary URLs.
///
/// The disk talks to the bucket's S3-compatible API directly, without the AWS SDK, so it needs no
/// Cargo feature. Its requests use path-style URLs and send no ACL, because buckets set the
/// visibility of all of their files.
///
/// ```
/// use laravel::config::filesystems::LaravelCloudDisk;
///
/// let avatars = LaravelCloudDisk::new(
///     "avatars",
///     "https://0123456789abcdef.r2.cloudflarestorage.com",
///     "access-key-id",
///     "access-key-secret",
/// )
/// .public_url("https://avatars.laravel.cloud");
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct LaravelCloudDisk {
    /// The bucket's name.
    pub bucket: String,
    /// The bucket's S3-compatible endpoint, without the bucket's name.
    pub endpoint: String,
    /// The region that requests are signed for, which is `auto` unless Laravel Cloud says
    /// otherwise.
    pub region: String,
    /// The access key that signs the disk's requests.
    pub credentials: S3Credentials,
    /// The base of the disk's public URLs, or `None` for a private bucket.
    pub public_url: Option<String>,
}

impl LaravelCloudDisk {
    /// Returns a disk for a private bucket, signed with the given access key.
    pub fn new(
        bucket: impl Into<String>,
        endpoint: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
    ) -> Self {
        Self {
            bucket: bucket.into(),
            endpoint: endpoint.into(),
            region: "auto".into(),
            credentials: S3Credentials {
                access_key: access_key.into(),
                secret_key: secret_key.into(),
                session_token: None,
            },
            public_url: None,
        }
    }

    /// Sets the base URL of a public bucket's files.
    pub fn public_url(mut self, url: impl Into<String>) -> Self {
        self.public_url = Some(url.into());
        self
    }
}

/// The buckets in `LARAVEL_CLOUD_DISK_CONFIG`.
struct CloudDisks(Vec<CloudDisk>);

#[derive(Deserialize)]
struct CloudDisk {
    disk: String,
    bucket: String,
    endpoint: String,
    access_key_id: String,
    access_key_secret: String,
    url: Option<String>,
    region: Option<String>,
    #[serde(default)]
    is_default: bool,
}

impl FromStr for CloudDisks {
    type Err = serde_json::Error;

    fn from_str(json: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(json).map(Self)
    }
}

/// A disk that reads from a fallback disk while you move files to a primary disk.
///
/// Reads try the primary first. Writes go to the primary, and deletes remove the file from both
/// disks. When a read finds the file on the fallback, [`promotion`](Self::promotion) decides
/// whether the disk copies the file to the primary.
///
/// ```
/// use laravel::config::filesystems::ReadThroughDisk;
///
/// let uploads = ReadThroughDisk::new("s3", "local");
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct ReadThroughDisk {
    /// The name of the disk that receives writes and promoted files.
    pub primary: String,
    /// The name of the disk that reads use when the primary doesn't have a file.
    pub fallback: String,
    /// What a read does with a file that it finds on the fallback.
    pub promotion: Promotion,
}

impl ReadThroughDisk {
    /// Returns a read-through disk over two named disks, with [`Promotion::BestEffort`].
    pub fn new(primary: impl Into<String>, fallback: impl Into<String>) -> Self {
        Self {
            primary: primary.into(),
            fallback: fallback.into(),
            promotion: Promotion::BestEffort,
        }
    }
    /// Leaves files that reads find on the fallback where they are, with [`Promotion::Disabled`].
    pub fn without_promotion(mut self) -> Self {
        self.promotion = Promotion::Disabled;
        self
    }
    /// Makes a read fail when copying the file to the primary fails, with [`Promotion::Required`].
    pub fn throw_on_promotion_failure(mut self) -> Self {
        self.promotion = Promotion::Required;
        self
    }
}

/// Whether a read-through disk copies a file that it reads from its fallback to its primary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Promotion {
    /// Serves the fallback's file without copying it.
    Disabled,
    /// Copies the file. If the copy fails, the disk reports the error and serves the file anyway.
    #[default]
    BestEffort,
    /// Copies the file, and fails the read if the copy fails.
    Required,
}

impl From<LocalDisk> for DiskConfig {
    fn from(value: LocalDisk) -> Self {
        Self::Local(value)
    }
}
impl From<S3Disk> for DiskConfig {
    fn from(value: S3Disk) -> Self {
        Self::S3(value)
    }
}
impl From<LaravelCloudDisk> for DiskConfig {
    fn from(value: LaravelCloudDisk) -> Self {
        Self::LaravelCloud(value)
    }
}
impl From<ReadThroughDisk> for DiskConfig {
    fn from(value: ReadThroughDisk) -> Self {
        Self::ReadThrough(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_s3_disk_has_no_root_until_it_is_given_one() {
        let disk = S3Disk::new("acme", "us-east-1");
        assert_eq!(disk.root, "");

        let rooted = S3Disk::new("acme", "us-east-1").root("files/uploads");
        assert_eq!(rooted.root, "files/uploads");
        assert_eq!((rooted.bucket.as_str(), rooted.region.as_str()), ("acme", "us-east-1"));
    }

    #[test]
    fn laravel_clouds_buckets_become_disks_and_choose_the_default() {
        let env = Env::from_iter([
            ("FILESYSTEM_DISK", "local"),
            (
                "LARAVEL_CLOUD_DISK_CONFIG",
                r#"[{"disk":"s3","access_key_id":"key-1","access_key_secret":"secret-1","bucket":"fls-private",
                    "url":null,"endpoint":"https://account.r2.cloudflarestorage.com","is_default":true},
                    {"disk":"avatars","access_key_id":"key-2","access_key_secret":"secret-2","bucket":"fls-public",
                    "url":"https://fls-public.laravel.cloud","endpoint":"https://account.r2.cloudflarestorage.com",
                    "region":"eu","is_default":false,"credentials":null}]"#,
            ),
        ]);
        let filesystems = Filesystems::from_env(&env);

        assert_eq!(filesystems.default, "s3");
        let DiskConfig::LaravelCloud(private) = &filesystems.disks["s3"] else {
            panic!("Laravel Cloud's `s3` bucket replaces the S3 disk");
        };
        assert_eq!(
            (
                private.bucket.as_str(),
                private.endpoint.as_str(),
                private.region.as_str()
            ),
            ("fls-private", "https://account.r2.cloudflarestorage.com", "auto")
        );
        assert_eq!(
            (
                private.credentials.access_key.as_str(),
                private.credentials.secret_key.as_str()
            ),
            ("key-1", "secret-1")
        );
        assert_eq!(private.public_url, None);
        let DiskConfig::LaravelCloud(public) = &filesystems.disks["avatars"] else {
            panic!("each bucket becomes a Laravel Cloud disk");
        };
        assert_eq!(public.region, "eu");
        assert_eq!(public.public_url.as_deref(), Some("https://fls-public.laravel.cloud"));
        assert!(matches!(filesystems.disks["public"], DiskConfig::Local(_)));
    }

    #[test]
    fn invalid_laravel_cloud_disk_config_is_reported_and_adds_no_disks() {
        let env = Env::from_iter([("LARAVEL_CLOUD_DISK_CONFIG", r#"[{"disk":"s3"}]"#)]);
        let filesystems = Filesystems::from_env(&env);

        assert!(matches!(filesystems.disks["s3"], DiskConfig::S3(_)));
        assert_eq!(filesystems.default, "local");
        assert!(env.validate().is_err());
    }
}
