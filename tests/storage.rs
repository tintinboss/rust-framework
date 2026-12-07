use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use laravel::config::filesystems::{Filesystems, LocalDisk, ReadThroughDisk};
use laravel::storage::{Disk, InvalidPath, NotFound, StorageManager, TooLarge};

fn application() -> laravel::Application {
    laravel::Application::configure()
        .replace_env(laravel::config::Env::default())
        .create()
}

fn fixture() -> (tempfile::TempDir, StorageManager) {
    let root = tempfile::tempdir().unwrap();
    let mut config = Filesystems::default();
    config.add_disk("primary", LocalDisk::new("primary"));
    config.add_disk("fallback", LocalDisk::new("fallback"));
    config.add_disk("through", ReadThroughDisk::new("primary", "fallback"));
    config.add_disk(
        "no-copy",
        ReadThroughDisk::new("primary", "fallback").without_promotion(),
    );
    config.add_disk(
        "strict",
        ReadThroughDisk::new("primary", "fallback").throw_on_promotion_failure(),
    );
    let manager = StorageManager::new(&config, root.path());
    (root, manager)
}

#[laravel::test(app = crate::storage::application)]
async fn lookup_is_lazy_and_validates_cycles(_app: laravel::Application) {
    let (root, manager) = fixture();
    manager.disk("through").unwrap();
    assert!(!root.path().join("primary").exists());
    assert!(!root.path().join("fallback").exists());
    let unknown = manager.disk("unknown").unwrap_err();
    assert_eq!(unknown.to_string(), "disk `unknown` isn't defined");

    let mut config = Filesystems::default();
    config.add_disk("a", ReadThroughDisk::new("b", "local"));
    config.add_disk("b", ReadThroughDisk::new("a", "local"));
    let cycle = StorageManager::new(&config, root.path()).disk("a").unwrap_err();
    assert!(cycle.to_string().contains("reads through itself"), "{cycle}");
}

#[laravel::test(app = crate::storage::application)]
async fn local_files_metadata_json_limits_and_directories(_app: laravel::Application) {
    let (root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    disk.put("reports/one.json", r#"{"count":2}"#).await.unwrap();
    let greeting = String::from("hello");
    disk.put("hello.txt", &greeting).await.unwrap();
    assert_eq!(disk.get("hello.txt").await.unwrap(), greeting);
    assert_eq!(disk.size("hello.txt").await.unwrap(), 5);
    assert_eq!(
        disk.mime_type("hello.txt").await.unwrap().as_deref(),
        Some("text/plain")
    );
    assert!(disk.last_modified("hello.txt").await.unwrap().is_some());
    assert_eq!(
        disk.json::<serde_json::Value>("reports/one.json").await.unwrap(),
        serde_json::json!({"count": 2})
    );
    let too_large = disk.get_with_limit("hello.txt", 4).await.unwrap_err();
    assert_eq!(too_large.downcast_ref::<TooLarge>().map(TooLarge::limit), Some(4));
    assert_eq!(disk.get_with_limit("hello.txt", 5).await.unwrap(), "hello");
    let absent = disk.get("absent").await.unwrap_err();
    assert_eq!(absent.status(), 500);
    assert_eq!(absent.downcast_ref::<NotFound>().map(NotFound::path), Some("absent"));
    assert!(disk.missing("absent").await.unwrap());
    assert_eq!(disk.files("").try_collect::<Vec<_>>().await.unwrap(), ["hello.txt"]);
    assert_eq!(disk.directories("").try_collect::<Vec<_>>().await.unwrap(), ["reports"]);
    let mut files = disk.all_files("").try_collect::<Vec<_>>().await.unwrap();
    files.sort();
    assert_eq!(files, ["hello.txt", "reports/one.json"]);
    disk.make_directory("empty/child").await.unwrap();
    disk.make_directory("empty/child").await.unwrap();
    let mut directories = disk.all_directories("").try_collect::<Vec<_>>().await.unwrap();
    directories.sort();
    assert_eq!(directories, ["empty", "empty/child", "reports"]);
    disk.delete_directory("reports").await.unwrap();
    assert!(!root.path().join("primary/reports").exists());
    disk.delete("hello.txt").await.unwrap();
    disk.delete("hello.txt").await.unwrap();
    disk.delete_directory("absent").await.unwrap();
    assert!(disk.delete_directory("").await.is_err());
}

#[laravel::test(app = crate::storage::application)]
async fn local_puts_ignore_per_file_options_and_write_identical_bytes(_app: laravel::Application) {
    use laravel::storage::PutOptions;

    let (root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    disk.put("plain.css", "h1{color:red}").await.unwrap();
    disk.put_with(
        "styled.txt",
        "h1{color:red}",
        PutOptions::default()
            .content_type("text/css; charset=UTF-8")
            .cache_control("public, max-age=31536000, immutable"),
    )
    .await
    .unwrap();

    // Local disk: the options change nothing, so the files are byte-identical and the type stays
    // the one the name implies, as Laravel's local driver does.
    assert_eq!(
        std::fs::read(root.path().join("primary/plain.css")).unwrap(),
        std::fs::read(root.path().join("primary/styled.txt")).unwrap()
    );
    assert_eq!(disk.get("styled.txt").await.unwrap(), "h1{color:red}");
    assert_eq!(
        disk.mime_type("styled.txt").await.unwrap().as_deref(),
        Some("text/plain")
    );
}

#[laravel::test(app = crate::storage::application)]
async fn opened_stream_keeps_original_file_and_its_metadata(_app: laravel::Application) {
    let (_root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    disk.put("file.txt", "original").await.unwrap();
    let mut read = disk.read_stream("file.txt").await.unwrap();
    disk.put("file.txt", "replacement is longer").await.unwrap();
    assert_eq!(read.metadata.size, 8);
    assert_eq!(read.stream.next().await.unwrap().unwrap(), "original");
    assert!(read.stream.next().await.is_none());
    assert_eq!(disk.get("file.txt").await.unwrap(), "replacement is longer");
}

#[laravel::test(app = crate::storage::application)]
async fn write_stream_accepts_client_chunks_and_read_streams(_app: laravel::Application) {
    laravel::storage::fake("local").unwrap();
    let _http = laravel::http::client::fake().with(
        "https://example.com/export.csv",
        laravel::http::client::response().body("a,b\n1,2\n"),
    );

    let response = laravel::http::client::get("https://example.com/export.csv")
        .stream()
        .await
        .unwrap();
    laravel::storage::write_stream("exports/orders.csv", response.chunks())
        .await
        .unwrap();
    assert_eq!(laravel::storage::get("exports/orders.csv").await.unwrap(), "a,b\n1,2\n");

    let file = laravel::storage::read_stream("exports/orders.csv").await.unwrap();
    laravel::storage::write_stream("exports/copy.csv", file.stream)
        .await
        .unwrap();
    assert_eq!(laravel::storage::get("exports/copy.csv").await.unwrap(), "a,b\n1,2\n");
}

#[laravel::test(app = crate::storage::application)]
async fn failed_and_cancelled_writes_leave_old_file_and_clean_temporary_files(_app: laravel::Application) {
    let (root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    disk.put("file.txt", "original").await.unwrap();
    let chunks = futures_util::stream::iter([
        Ok(Bytes::from_static(b"partial")),
        Err(std::io::Error::other("source failed")),
    ]);
    assert!(disk.write_stream("file.txt", chunks).await.is_err());
    assert_eq!(disk.get("file.txt").await.unwrap(), "original");

    let (started, waiting) = tokio::sync::oneshot::channel();
    let writer = disk.clone();
    let task = laravel::task::spawn(async move {
        let stream = async_stream::try_stream! {
            yield Bytes::from_static(b"partial");
            let _ = started.send(());
            std::future::pending::<()>().await;
        };
        writer.write_stream::<_, laravel::Error>("file.txt", stream).await
    });
    waiting.await.unwrap();
    assert_eq!(disk.files("").try_collect::<Vec<_>>().await.unwrap(), ["file.txt"]);
    let staged = std::fs::read_dir(root.path().join("primary"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.starts_with(".laravel-storage-"))
        .unwrap();
    assert!(disk.get(&staged).await.is_err());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(disk.get("file.txt").await.unwrap(), "original");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let names = std::fs::read_dir(root.path().join("primary"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            if names == ["file.txt"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn cancelling_at_write_await_boundaries_never_publishes_partial_contents() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let app = application();
        let (root, manager) = fixture();
        let disk = manager.disk("primary").unwrap();
        for finish_io in [false, true] {
            let mut completed = false;
            let mut staged = false;
            for polls in 1..32 {
                app.scope(async || disk.put("file.txt", "original").await)
                    .await
                    .unwrap();
                let chunks = futures_util::stream::iter([
                    Ok::<_, std::io::Error>(Bytes::from_static(b"first-")),
                    Ok(Bytes::from_static(b"second-")),
                    Ok(Bytes::from_static(b"last")),
                ]);
                let mut write = Box::pin(app.scope(async || disk.write_stream("file.txt", chunks).await));
                for poll in 0..polls {
                    if let std::task::Poll::Ready(result) = futures_util::poll!(&mut write) {
                        result.unwrap();
                        completed = true;
                        break;
                    }
                    if finish_io || poll + 1 < polls {
                        tokio::task::spawn_blocking(|| {}).await.unwrap();
                    }
                }
                staged |= std::fs::read_dir(root.path().join("primary")).unwrap().count() > 1;
                drop(write);
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        tokio::task::spawn_blocking(|| {}).await.unwrap();
                        let contents = std::fs::read(root.path().join("primary/file.txt")).unwrap();
                        assert!(contents == b"original" || contents == b"first-second-last");
                        if std::fs::read_dir(root.path().join("primary")).unwrap().count() == 1 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                if completed {
                    assert_eq!(
                        app.scope(async || disk.get("file.txt").await).await.unwrap(),
                        "first-second-last"
                    );
                    break;
                }
            }
            if finish_io {
                assert!(staged, "exercise cancellation with an unpublished file");
            }
            assert!(completed, "also exercise successful publication");
        }
    });
}

#[cfg(unix)]
#[tokio::test]
async fn a_blocked_file_open_does_not_block_the_request_worker() {
    use std::os::unix::ffi::OsStrExt;
    let app = application();
    let (root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    app.scope(async || disk.put("file.txt", "original").await)
        .await
        .unwrap();
    let pipe = root.path().join("primary/pipe");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (release, waiting) = std::sync::mpsc::channel();
    let unblock = std::thread::spawn(move || {
        let responsive = waiting.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
        let _writer = std::fs::OpenOptions::new().write(true).open(pipe).unwrap();
        responsive
    });
    app.scope(async move || {
        let read = laravel::task::spawn(async move { disk.read_stream("pipe").await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = release.send(());
        assert!(read.await.unwrap().is_err());
    })
    .await;
    assert!(
        unblock.join().unwrap(),
        "a blocked filesystem open stalled the Tokio worker"
    );
}

#[laravel::test(app = crate::storage::application)]
async fn read_through_attributes_do_not_promote_but_stream_reads_finish_promotion(_app: laravel::Application) {
    let (_root, manager) = fixture();
    let primary = manager.disk("primary").unwrap();
    let fallback = manager.disk("fallback").unwrap();
    let through = manager.disk("through").unwrap();
    fallback.put("file.txt", "fallback").await.unwrap();
    assert!(through.exists("file.txt").await.unwrap());
    assert_eq!(through.size("file.txt").await.unwrap(), 8);
    assert_eq!(
        through.mime_type("file.txt").await.unwrap().as_deref(),
        Some("text/plain")
    );
    assert!(through.last_modified("file.txt").await.unwrap().is_some());
    assert!(primary.missing("file.txt").await.unwrap());
    assert!(through.files("").try_collect::<Vec<_>>().await.unwrap().is_empty());
    let mut read = through.read_stream("file.txt").await.unwrap();
    assert_eq!(primary.get("file.txt").await.unwrap(), "fallback");
    assert_eq!(read.stream.next().await.unwrap().unwrap(), "fallback");
    assert!(read.stream.next().await.is_none());
    primary.put("file.txt", "primary wins").await.unwrap();
    assert_eq!(through.get("file.txt").await.unwrap(), "primary wins");
    through.put("new.txt", "write").await.unwrap();
    assert_eq!(primary.get("new.txt").await.unwrap(), "write");
    assert!(fallback.missing("new.txt").await.unwrap());
    through.delete("file.txt").await.unwrap();
    assert!(primary.missing("file.txt").await.unwrap());
    assert!(fallback.missing("file.txt").await.unwrap());
    primary.put("old/primary", "a").await.unwrap();
    fallback.put("old/fallback", "b").await.unwrap();
    through.delete_directory("old").await.unwrap();
    assert!(primary.missing("old/primary").await.unwrap());
    assert!(fallback.missing("old/fallback").await.unwrap());
}

#[laravel::test(app = crate::storage::application)]
async fn read_through_can_disable_promotion_and_nest(_app: laravel::Application) {
    let (root, manager) = fixture();
    let fallback = manager.disk("fallback").unwrap();
    fallback.put("file.txt", "fallback").await.unwrap();
    let no_copy = manager.disk("no-copy").unwrap();
    assert_eq!(no_copy.get("file.txt").await.unwrap(), "fallback");
    assert!(manager.disk("primary").unwrap().missing("file.txt").await.unwrap());

    let mut config = Filesystems::default();
    config.add_disk("outer", LocalDisk::new("outer"));
    config.add_disk("nested", ReadThroughDisk::new("outer", "inner"));
    config.add_disk("inner", ReadThroughDisk::new("local", "public"));
    let manager = StorageManager::new(&config, root.path());
    manager.disk("public").unwrap().put("file.txt", "nested").await.unwrap();
    assert_eq!(manager.disk("nested").unwrap().get("file.txt").await.unwrap(), "nested");
    assert_eq!(manager.disk("local").unwrap().get("file.txt").await.unwrap(), "nested");
    assert_eq!(manager.disk("outer").unwrap().get("file.txt").await.unwrap(), "nested");
}

#[laravel::test(app = crate::storage::application)]
async fn promotion_failures_are_optional_but_primary_read_errors_never_fall_back(_app: laravel::Application) {
    let (root, manager) = fixture();
    let fallback = manager.disk("fallback").unwrap();
    fallback.put("blocked/file.txt", "fallback").await.unwrap();
    let primary = manager.disk("primary").unwrap();
    primary.put("blocked", "not a directory").await.unwrap();
    assert!(manager.disk("through").unwrap().get("blocked/file.txt").await.is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("primary/escape")).unwrap();
        fallback.put("escape/file.txt", "fallback").await.unwrap();
        assert!(manager.disk("through").unwrap().get("escape/file.txt").await.is_err());
    }

    primary.make_directory("directory.txt").await.unwrap();
    fallback.put("directory.txt", "fallback").await.unwrap();
    assert_eq!(
        manager.disk("through").unwrap().get("directory.txt").await.unwrap(),
        "fallback"
    );
    assert!(manager.disk("strict").unwrap().get("directory.txt").await.is_err());
}

#[tokio::test]
async fn optional_promotion_failures_are_reported() {
    let reported = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = laravel::Application::configure()
        .replace_env(laravel::config::Env::default())
        .with_errors({
            let reported = reported.clone();
            move |errors, _| {
                errors.report_all(move |error| reported.lock().unwrap().push(error.to_string()));
            }
        })
        .create();
    let (root, manager) = fixture();

    let contents = app
        .scope(async || {
            manager
                .disk("primary")
                .unwrap()
                .make_directory("directory.txt")
                .await
                .unwrap();
            manager
                .disk("fallback")
                .unwrap()
                .put("directory.txt", "fallback")
                .await
                .unwrap();
            manager.disk("through").unwrap().get("directory.txt").await.unwrap()
        })
        .await;

    assert_eq!(contents, "fallback");
    let reported = reported.lock().unwrap();
    assert_eq!(reported.len(), 1, "{reported:?}");
    let destination = root.path().join("primary/directory.txt");
    assert!(
        reported[0].starts_with(&format!("can't write `{}`: ", destination.display())),
        "{reported:?}"
    );
}

#[laravel::test(app = crate::storage::application)]
async fn copies_and_moves_stream_across_disks_without_promoting_the_source(_app: laravel::Application) {
    let (_root, manager) = fixture();
    let primary = manager.disk("primary").unwrap();
    let fallback = manager.disk("fallback").unwrap();
    let through = manager.disk("through").unwrap();
    fallback.put("source", "contents").await.unwrap();
    through.copy("source", "copy").await.unwrap();
    assert_eq!(primary.get("copy").await.unwrap(), "contents");
    assert!(primary.missing("source").await.unwrap());
    fallback.move_to_disk_as(&primary, "source", "moved").await.unwrap();
    assert!(fallback.missing("source").await.unwrap());
    assert_eq!(primary.get("moved").await.unwrap(), "contents");
    primary.put("blocked", "file").await.unwrap();
    fallback.put("source", "keep me").await.unwrap();
    assert!(
        fallback
            .move_to_disk_as(&primary, "source", "blocked/child")
            .await
            .is_err()
    );
    assert_eq!(fallback.get("source").await.unwrap(), "keep me");
    assert!(primary.move_to("moved", "./moved").await.is_err());
    assert_eq!(primary.get("moved").await.unwrap(), "contents");
    assert!(through.move_to_disk(&primary, "source").await.is_err());
    assert_eq!(fallback.get("source").await.unwrap(), "keep me");
    through.move_to("source", "renamed").await.unwrap();
    assert_eq!(primary.get("renamed").await.unwrap(), "keep me");
    assert!(fallback.missing("source").await.unwrap());
    fallback.put("cross-disk", "promote me").await.unwrap();
    let destination = manager.build(LocalDisk::new("destination")).unwrap();
    through.copy_to_disk(&destination, "cross-disk").await.unwrap();
    assert_eq!(primary.get("cross-disk").await.unwrap(), "promote me");
    assert_eq!(destination.get("cross-disk").await.unwrap(), "promote me");
}

#[cfg(unix)]
#[laravel::test(app = crate::storage::application)]
async fn moves_within_a_local_disk_rename_the_file(_app: laravel::Application) {
    use std::os::unix::fs::MetadataExt;
    let (root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    disk.put("drafts/report.txt", "final").await.unwrap();
    let inode = std::fs::metadata(root.path().join("primary/drafts/report.txt"))
        .unwrap()
        .ino();

    disk.move_to("drafts/report.txt", "archive/2026/report.txt")
        .await
        .unwrap();

    assert!(disk.missing("drafts/report.txt").await.unwrap());
    assert_eq!(disk.get("archive/2026/report.txt").await.unwrap(), "final");
    let moved = std::fs::metadata(root.path().join("primary/archive/2026/report.txt")).unwrap();
    assert_eq!(moved.ino(), inode);
}

#[cfg(unix)]
#[laravel::test(app = crate::storage::application)]
async fn local_writes_publish_public_files_world_readable_and_private_files_owner_only(_app: laravel::Application) {
    use std::os::unix::fs::PermissionsExt;
    let (root, manager) = fixture();
    manager
        .disk("public")
        .unwrap()
        .put("avatar.png", "public")
        .await
        .unwrap();
    manager
        .disk("primary")
        .unwrap()
        .put("secret.txt", "private")
        .await
        .unwrap();

    let mode = |path: &str| std::fs::metadata(root.path().join(path)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("storage/app/public/avatar.png"), 0o644);
    assert_eq!(mode("primary/secret.txt"), 0o600);
}

#[laravel::test(app = crate::storage::application)]
async fn fakes_of_unmounted_disks_generate_application_urls(_app: laravel::Application) {
    use laravel::storage;
    use std::time::Duration;
    let disk = storage::fake("s3").unwrap();

    assert_eq!(
        disk.url("avatars/a photo.png").await.unwrap(),
        "http://localhost/s3/avatars/a%20photo.png"
    );
    let download = disk.temporary_url("report.pdf", Duration::from_secs(60)).await.unwrap();
    assert!(
        download.starts_with("http://localhost/s3/report.pdf?expires="),
        "{download}"
    );
    assert!(download.ends_with("&operation=download"), "{download}");
    let upload = disk
        .temporary_upload_url("incoming/file.bin", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(upload.method, http::Method::PUT);
    assert!(
        upload.url.starts_with("http://localhost/s3/incoming/file.bin?expires="),
        "{}",
        upload.url
    );
    assert!(upload.url.ends_with("&operation=upload"), "{}", upload.url);
}

#[cfg(unix)]
#[laravel::test(app = crate::storage::application)]
async fn local_confinement_rejects_symlink_escapes_and_identity_aliases(_app: laravel::Application) {
    use std::os::unix::fs::symlink;
    let (root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    disk.put("real/file.txt", "safe").await.unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    symlink(outside.path(), root.path().join("primary/escape")).unwrap();
    assert!(disk.get("escape/secret.txt").await.is_err());
    assert!(disk.put("escape/secret.txt", "overwrite").await.is_err());
    assert!(disk.delete("escape/secret.txt").await.is_err());
    assert_eq!(
        std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "secret"
    );
    symlink("real", root.path().join("primary/alias")).unwrap();
    assert!(disk.move_to("real/file.txt", "alias/file.txt").await.is_err());
    std::fs::hard_link(
        root.path().join("primary/real/file.txt"),
        root.path().join("primary/hardlink"),
    )
    .unwrap();
    assert!(disk.copy("real/file.txt", "hardlink").await.is_err());
    let alias = manager.build(LocalDisk::new(root.path().join("primary"))).unwrap();
    assert!(disk.move_to_disk(&alias, "real/file.txt").await.is_err());
    assert_eq!(disk.get("real/file.txt").await.unwrap(), "safe");
    for path in [
        "../outside",
        "/absolute",
        "real/../../escape",
        "real\\file",
        "bad\0name",
    ] {
        let invalid = disk.put(path, "no").await.unwrap_err();
        assert_eq!(invalid.downcast_ref::<InvalidPath>().map(InvalidPath::path), Some(path));
        assert_eq!(invalid.status(), 500);
        assert!(disk.get(path).await.unwrap_err().is::<InvalidPath>());
    }
}

#[laravel::test(app = crate::storage::application)]
async fn fakes_are_isolated_and_reject_late_installation(_app: laravel::Application) {
    let (root, manager) = fixture();
    let primary = manager.fake("primary").unwrap();
    let fallback = manager.fake("fallback").unwrap();
    primary.put("file", "one").await.unwrap();
    fallback.assert_missing("file").await;
    primary.assert_exists("file").await;
    primary.assert_contents("file", "one").await;
    let disk: Disk = (*primary).clone();
    manager.disk("primary").unwrap();
    assert!(manager.fake("primary").is_err());
    drop(primary);
    drop(manager);
    assert_eq!(disk.get("file").await.unwrap(), "one");
    assert!(!root.path().join("primary").exists());
    let (_other_root, other_manager) = fixture();
    let other = other_manager.fake("primary").unwrap();
    other.assert_missing("file").await;
    let unknown = other_manager.fake("unknown").unwrap_err();
    assert_eq!(unknown.to_string(), "disk `unknown` isn't defined");
}

#[cfg(feature = "s3")]
#[laravel::test(app = crate::storage::application)]
async fn s3_lookup_and_presigning_are_offline_and_acl_free(_app: laravel::Application) {
    use laravel::config::filesystems::{S3Credentials, S3Disk};
    let (_root, manager) = fixture();
    let mut config = S3Disk::new("bucket", "us-east-1");
    config.endpoint = Some("http://127.0.0.1:1".into());
    config.path_style = true;
    config.credentials = Some(S3Credentials {
        access_key: "test-key".into(),
        secret_key: "test-secret".into(),
        session_token: None,
    });
    let disk = manager.build(config).unwrap();
    let signed = disk
        .temporary_upload_url("folder/file.txt", std::time::Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(signed.method, http::Method::PUT);
    assert!(signed.url.contains("/bucket/folder/file.txt?"));
    assert!(signed.url.contains("X-Amz-Signature="));
    assert!(!signed.headers.contains_key("x-amz-acl"));
    assert!(!signed.url.contains("x-amz-acl"));
}

#[laravel::test(app = crate::storage::application)]
async fn laravel_cloud_disks_presign_offline_and_only_public_buckets_have_urls(_app: laravel::Application) {
    use laravel::config::filesystems::LaravelCloudDisk;
    let (_root, manager) = fixture();
    let private = manager
        .build(LaravelCloudDisk::new(
            "fls-private",
            "http://127.0.0.1:1",
            "test-key",
            "test-secret",
        ))
        .unwrap();
    let upload = private
        .temporary_upload_url("folder/a b.txt", std::time::Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(upload.method, http::Method::PUT);
    assert!(upload.headers.is_empty());
    let url = url::Url::parse(&upload.url).unwrap();
    assert_eq!(url.path(), "/fls-private/folder/a%20b.txt");
    let query = url.query_pairs().collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(query["X-Amz-Expires"], "60");
    assert_eq!(query["X-Amz-SignedHeaders"], "host");
    assert!(
        query["X-Amz-Credential"].starts_with("test-key/")
            && query["X-Amz-Credential"].ends_with("/auto/s3/aws4_request")
    );
    assert_eq!(query["X-Amz-Signature"].len(), 64);
    let download = private
        .temporary_url("folder/a b.txt", std::time::Duration::from_secs(60))
        .await
        .unwrap();
    assert_ne!(download, upload.url);
    let too_long = private
        .temporary_url("folder/a b.txt", std::time::Duration::from_secs(8 * 24 * 60 * 60))
        .await
        .unwrap_err();
    assert!(too_long.to_string().contains("seven days"), "{too_long}");
    assert!(private.url("avatar.png").await.is_err());

    let public = manager
        .build(
            LaravelCloudDisk::new("fls-public", "http://127.0.0.1:1", "test-key", "test-secret")
                .public_url("https://fls-public.laravel.cloud/"),
        )
        .unwrap();
    assert_eq!(
        public.url("avatars/a b.png").await.unwrap(),
        "https://fls-public.laravel.cloud/avatars/a%20b.png"
    );
    let missing_bucket = manager
        .build(LaravelCloudDisk::new("", "http://127.0.0.1:1", "key", "secret"))
        .unwrap_err();
    assert_eq!(
        missing_bucket.to_string(),
        "the disk configuration is invalid: Laravel Cloud disks need a bucket"
    );
}

#[tokio::test]
async fn application_helpers_share_fakes_only_with_their_application() {
    use laravel::{Application, config::Env, storage};
    let first = Application::configure().replace_env(Env::default()).create();
    let second = Application::configure().replace_env(Env::default()).create();
    first
        .scope(async || {
            let fake = storage::fake("local").unwrap();
            storage::default_disk().unwrap().put("file", "first").await.unwrap();
            fake.assert_contents("file", "first").await;
            assert!(storage::fake("local").is_err());
        })
        .await;
    second
        .scope(async || {
            let fake = storage::fake("local").unwrap();
            fake.assert_missing("file").await;
        })
        .await;
}

mod bucket_protocol {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        extract::{Request, State},
        response::Response,
    };
    use http::{Method, StatusCode, header};
    use laravel::config::filesystems::{DiskConfig, LaravelCloudDisk};
    use std::sync::{Arc, Mutex};

    /// The drivers that speak S3's protocol, which each test runs against.
    const DRIVERS: &[Driver] = &[
        #[cfg(feature = "s3")]
        Driver::S3,
        Driver::LaravelCloud,
    ];

    #[derive(Clone, Copy, Debug)]
    enum Driver {
        #[cfg(feature = "s3")]
        S3,
        LaravelCloud,
    }

    impl Driver {
        fn config(self, endpoint: &str, bucket: &str) -> DiskConfig {
            match self {
                #[cfg(feature = "s3")]
                Self::S3 => {
                    use laravel::config::filesystems::{S3Credentials, S3Disk};
                    let mut config = S3Disk::new(bucket, "us-east-1");
                    config.endpoint = Some(endpoint.into());
                    config.path_style = true;
                    config.credentials = Some(S3Credentials {
                        access_key: "test".into(),
                        secret_key: "test-secret".into(),
                        session_token: None,
                    });
                    config.into()
                }
                Self::LaravelCloud => LaravelCloudDisk::new(bucket, endpoint, "test", "test-secret").into(),
            }
        }
    }

    #[derive(Default)]
    struct Recording {
        requests: Vec<(Method, String, Bytes)>,
        ranges: Vec<(String, String)>,
        /// The object path and headers of each `PUT`, for the per-file metadata tests.
        puts: Vec<(String, http::HeaderMap)>,
    }

    struct Server {
        url: String,
        recording: Arc<Mutex<Recording>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Server {
        async fn start() -> Self {
            let recording = Arc::new(Mutex::new(Recording::default()));
            let app = axum::Router::new().fallback(handle).with_state(recording.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self { url, recording, task }
        }

        fn disk(&self, manager: &StorageManager, driver: Driver, bucket: &str) -> Disk {
            manager.build(driver.config(&self.url, bucket)).unwrap()
        }
    }

    async fn handle(State(recording): State<Arc<Mutex<Recording>>>, request: Request) -> Response {
        assert!(!request.headers().contains_key("x-amz-acl"));
        assert!(
            request.headers()[header::AUTHORIZATION]
                .to_str()
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 ")
        );
        let method = request.method().clone();
        let uri = request.uri().to_string();
        let path = request.uri().path().to_owned();
        let query = request.uri().query().unwrap_or_default().to_owned();
        let headers = request.headers().clone();
        let range = request.headers().get(header::RANGE).cloned();
        let condition = request.headers().get(header::IF_MATCH).cloned();
        let body = to_bytes(request.into_body(), 10 * 1024 * 1024).await.unwrap();
        let mut recording = recording.lock().unwrap();
        recording.requests.push((method.clone(), uri, body));
        if method == Method::PUT {
            recording.puts.push((path.clone(), headers));
        }
        let xml = if method == Method::HEAD {
            return Response::builder()
                .header(header::CONTENT_LENGTH, "7")
                .header(header::ETAG, "\"original\"")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::empty())
                .unwrap();
        } else if method == Method::GET && query.contains("list-type=2") {
            if query.contains("continuation-token=") {
                "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>second.txt</Key><Size>1</Size></Contents></ListBucketResult>"
            } else {
                "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken><Contents><Key>first.txt</Key><Size>1</Size></Contents></ListBucketResult>"
            }
        } else if method == Method::GET && path.ends_with("/missing") {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from(
                    "<Error><Code>NoSuchKey</Code><Message>missing</Message></Error>",
                ))
                .unwrap();
        } else if method == Method::GET && path.ends_with("/failure") {
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::from(
                    "<Error><Code>AccessDenied</Code><Message>read denied</Message></Error>",
                ))
                .unwrap();
        } else if method == Method::GET
            && let Some(range) = range
        {
            let range = range.to_str().unwrap().to_owned();
            let condition = condition.unwrap().to_str().unwrap().to_owned();
            recording.ranges.push((range.clone(), condition.clone()));
            assert_eq!(condition, "\"original\"");
            if path.ends_with("/replaced") {
                return Response::builder().status(412).body(Body::empty()).unwrap();
            }
            let (start, end) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            let start: usize = start.parse().unwrap();
            let end: usize = end.parse().unwrap();
            return Response::builder()
                .status(206)
                .header(header::CONTENT_TYPE, "text/plain")
                .header(
                    header::CONTENT_RANGE,
                    if path.ends_with("/wrong-range") {
                        "bytes 0-6/7".to_owned()
                    } else {
                        format!("bytes {start}-{end}/7")
                    },
                )
                .body(Body::from(&"payload"[start..=end]))
                .unwrap();
        } else if method == Method::GET {
            return Response::builder()
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("payload"))
                .unwrap();
        } else if method == Method::POST && query.contains("uploads") {
            "<InitiateMultipartUploadResult><Bucket>target</Bucket><Key>large</Key><UploadId>upload-1</UploadId></InitiateMultipartUploadResult>"
        } else if method == Method::POST && query.contains("uploadId=") {
            "<CompleteMultipartUploadResult><Location>http://example.test/large</Location><Bucket>target</Bucket><Key>large</Key><ETag>etag</ETag></CompleteMultipartUploadResult>"
        } else {
            ""
        };
        Response::builder()
            .header(header::ETAG, "\"etag\"")
            .header(header::CONTENT_TYPE, "application/xml")
            .body(Body::from(xml))
            .unwrap()
    }

    #[laravel::test(app = crate::storage::application)]
    async fn cross_endpoint_move_transfers_contents_and_listing_paginates(_app: laravel::Application) {
        for &driver in DRIVERS {
            let (_root, manager) = fixture();
            let server = Server::start().await;
            let other = Server::start().await;
            let source = server.disk(&manager, driver, "source");
            let destination = other.disk(&manager, driver, "target");
            assert_eq!(source.metadata("file").await.unwrap().size, 7);
            assert!(source.get("missing").await.unwrap_err().is::<NotFound>());
            source.move_to_disk(&destination, "file").await.unwrap();
            let files = destination.all_files("").try_collect::<Vec<_>>().await.unwrap();
            assert_eq!(files, ["first.txt", "second.txt"]);
            let recording = server.recording.lock().unwrap();
            assert!(
                recording
                    .requests
                    .iter()
                    .any(|(method, uri, _)| *method == Method::DELETE && uri.split('?').next() == Some("/source/file"))
            );
            let recording = other.recording.lock().unwrap();
            let (_, _, contents) = recording
                .requests
                .iter()
                .find(|(method, uri, _)| *method == Method::PUT && uri.split('?').next() == Some("/target/file"))
                .unwrap();
            assert_eq!(contents, "payload");
        }
    }

    #[laravel::test(app = crate::storage::application)]
    async fn bucket_puts_carry_per_file_content_type_and_cache_control(_app: laravel::Application) {
        use laravel::storage::PutOptions;

        for &driver in DRIVERS {
            let (_root, manager) = fixture();
            let server = Server::start().await;
            let disk = server.disk(&manager, driver, "source");

            disk.put_with(
                "assets/entry.7f3a",
                "h1{color:red}",
                PutOptions::default()
                    .content_type("text/css; charset=UTF-8")
                    .cache_control("public, max-age=31536000, immutable"),
            )
            .await
            .unwrap();
            disk.put("theme/app.css", "h1{color:red}").await.unwrap();

            let recording = server.recording.lock().unwrap();
            let explicit = recording
                .puts
                .iter()
                .find(|(path, _)| path == "/source/assets/entry.7f3a")
                .expect("the explicit put reached the bucket");
            assert_eq!(
                explicit.1[header::CONTENT_TYPE].to_str().unwrap(),
                "text/css; charset=UTF-8"
            );
            assert_eq!(
                explicit.1[header::CACHE_CONTROL].to_str().unwrap(),
                "public, max-age=31536000, immutable"
            );

            // Without options the type is still guessed from the key, and no cache metadata is set.
            let guessed = recording
                .puts
                .iter()
                .find(|(path, _)| path == "/source/theme/app.css")
                .expect("the unoptioned put reached the bucket");
            assert_eq!(guessed.1[header::CONTENT_TYPE].to_str().unwrap(), "text/css");
            assert!(!guessed.1.contains_key(header::CACHE_CONTROL));
        }
    }

    #[tokio::test]
    async fn http_ranges_request_only_selected_bucket_bytes_and_reject_changed_objects() {
        for &driver in DRIVERS {
            use laravel::testing::MakesHttpRequests;

            let (_root, manager) = fixture();
            let server = Server::start().await;
            let disk = server.disk(&manager, driver, "source");
            let app = laravel::Application::configure()
                .replace_env(laravel::config::Env::default())
                .with_config(|config, _| {
                    config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                        laravel::crypt::Cipher::Aes256Cbc,
                    ));
                    config.session.driver = laravel::config::session::Driver::Memory;
                })
                .with_routing(move |routing, _| {
                    routing.web(move |route| {
                        for path in ["file", "replaced", "wrong-range"] {
                            let disk = disk.clone();
                            route.get(&format!("/{path}"), move || {
                                let disk = disk.clone();
                                async move { disk.response(path) }
                            });
                        }
                    });
                })
                .create();
            for (range, content_range, body) in [("bytes=2-4", "bytes 2-4/7", "ylo"), ("bytes=-2", "bytes 5-6/7", "ad")]
            {
                let response = app.get("/file").header("range", range).await;
                response
                    .assert_status(206)
                    .assert_header("content-range", content_range);
                assert_eq!(response.text(), body);
            }
            assert_eq!(
                server.recording.lock().unwrap().ranges,
                [
                    ("bytes=2-4".into(), "\"original\"".into()),
                    ("bytes=5-6".into(), "\"original\"".into()),
                ]
            );
            app.get("/file")
                .header("range", "bytes=7-")
                .await
                .assert_status(416)
                .assert_header("content-range", "bytes */7");
            for path in ["/replaced", "/wrong-range"] {
                app.get(path).header("range", "bytes=2-4").await.assert_status(500);
            }
            let full = app
                .get("/file")
                .header("range", "bytes=2-4")
                .header("if-range", "\"old\"")
                .await;
            full.assert_ok();
            assert_eq!(full.text(), "payload");

            server.recording.lock().unwrap().requests.clear();
            let head = app.request(Method::HEAD, "/file").await;
            head.assert_ok().assert_header("content-length", "7");
            assert_eq!(head.text(), "");
            let requests = server.recording.lock().unwrap();
            assert_eq!(requests.requests.len(), 1, "{:?}", requests.requests);
            assert_eq!(requests.requests[0].0, Method::HEAD);
        }
    }

    #[laravel::test(app = crate::storage::application)]
    async fn read_through_primary_hits_use_a_single_request(_app: laravel::Application) {
        for &driver in DRIVERS {
            let root = tempfile::tempdir().unwrap();
            let server = Server::start().await;
            let mut config = Filesystems::default();
            config.add_disk("primary", driver.config(&server.url, "primary"));
            config.add_disk("fallback", LocalDisk::new("fallback"));
            config.add_disk("through", ReadThroughDisk::new("primary", "fallback"));
            let manager = StorageManager::new(&config, root.path());
            let through = manager.disk("through").unwrap();

            assert_eq!(through.metadata("file").await.unwrap().size, 7);
            {
                let mut recording = server.recording.lock().unwrap();
                assert_eq!(recording.requests.len(), 1, "{:?}", recording.requests);
                assert_eq!(recording.requests[0].0, Method::HEAD);
                recording.requests.clear();
            }

            assert_eq!(through.get("file").await.unwrap(), "payload");
            let recording = server.recording.lock().unwrap();
            assert_eq!(recording.requests.len(), 1, "{:?}", recording.requests);
            assert_eq!(recording.requests[0].0, Method::GET);
        }
    }

    #[laravel::test(app = crate::storage::application)]
    async fn read_error_on_existing_primary_never_reads_fallback(_app: laravel::Application) {
        for &driver in DRIVERS {
            let root = tempfile::tempdir().unwrap();
            let server = Server::start().await;
            let mut config = Filesystems::default();
            config.add_disk("primary", driver.config(&server.url, "primary"));
            config.add_disk("fallback", LocalDisk::new("fallback"));
            config.add_disk("through", ReadThroughDisk::new("primary", "fallback"));
            let manager = StorageManager::new(&config, root.path());
            manager
                .disk("fallback")
                .unwrap()
                .put("failure", "must not be served")
                .await
                .unwrap();
            let error = manager.disk("through").unwrap().get("failure").await.unwrap_err();
            assert!(!error.is::<NotFound>());
            assert_eq!(error.status(), 500);
            let recording = server.recording.lock().unwrap();
            assert!(
                recording
                    .requests
                    .iter()
                    .any(|(method, uri, _)| method == Method::GET && uri.starts_with("/primary/failure"))
            );
            assert!(
                recording
                    .requests
                    .iter()
                    .all(|(method, _, _)| method == Method::GET || method == Method::HEAD)
            );
        }
    }

    #[laravel::test(app = crate::storage::application)]
    async fn cancelled_multipart_upload_is_aborted_without_completing(_app: laravel::Application) {
        for &driver in DRIVERS {
            let (_root, manager) = fixture();
            let server = Server::start().await;
            let disk = server.disk(&manager, driver, "target");
            let (started, waiting) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let stream = async_stream::try_stream! {
                    yield Bytes::from(vec![b'a'; 8 * 1024 * 1024]);
                    let _ = started.send(());
                    std::future::pending::<()>().await;
                };
                disk.write_stream::<_, laravel::Error>("large", stream).await
            });
            waiting.await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let aborted = server
                        .recording
                        .lock()
                        .unwrap()
                        .requests
                        .iter()
                        .any(|(method, uri, _)| method == Method::DELETE && uri.contains("uploadId="));
                    if aborted {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let recording = server.recording.lock().unwrap();
            assert!(
                recording
                    .requests
                    .iter()
                    .any(|(method, uri, body)| method == Method::PUT
                        && uri.contains("partNumber=1")
                        && body.len() == 8 * 1024 * 1024)
            );
            assert!(
                !recording
                    .requests
                    .iter()
                    .any(|(method, uri, _)| method == Method::POST && uri.contains("uploadId="))
            );
        }
    }
}

#[laravel::test(app = crate::storage::application)]
async fn errors_point_to_the_call_that_returned_them(_app: laravel::Application) {
    let (_root, manager) = fixture();
    let disk = manager.disk("primary").unwrap();
    let through = manager.disk("through").unwrap();
    disk.put("hello.txt", "hello").await.unwrap();
    let at = |error: &laravel::Error| error.location().map(|location| (location.file(), location.line()));

    let line = line!() + 1;
    let error = disk.get("nope/missing.txt").await.unwrap_err();
    assert!(error.is::<NotFound>());
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.get("../../.env").await.unwrap_err();
    assert!(error.is::<InvalidPath>());
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = through.get("nope/missing.txt").await.unwrap_err();
    assert!(error.is::<NotFound>());
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.get_with_limit("hello.txt", 2).await.unwrap_err();
    assert!(error.is::<TooLarge>());
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.json::<serde_json::Value>("hello.txt").await.unwrap_err();
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.size("missing.txt").await.unwrap_err();
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.copy("missing.txt", "copy.txt").await.unwrap_err();
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.put("/absolute", "no").await.unwrap_err();
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = disk.download("../outside").unwrap_err();
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = manager.disk("unknown").unwrap_err();
    assert_eq!(at(&error), Some((file!(), line)));

    let line = line!() + 1;
    let error = laravel::storage::get("nope/missing.txt").await.unwrap_err();
    assert!(error.is::<NotFound>());
    assert_eq!(at(&error), Some((file!(), line)));
}
