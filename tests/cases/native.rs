use crate::support::origin::native_data;
use crate::support::*;
use reqwest::Method;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_metadata_cache() {
    let origin = Origin::new(Mode::Native);
    let mut h = Harness::new(std::slice::from_ref(&origin.url)).await;
    h.policy(json!({"retry_max_attempts":0})).await;
    let id = h.native("sample", TOKEN, true).await;
    let path = "/v/api/v1/media/range/sample";
    assert_eq!(h.job(&id).await["state"], "paused");
    assert_eq!(h.job(&id).await["downloaded"], 0);
    let sample = h
        .api(&format!("/downloads/{id}/cache-samples"), Some(json!({})))
        .await;
    assert!(sample["downloaded_bytes"].as_u64().unwrap() <= 3 * 1024 * 1024);
    assert_eq!(sample["segments"].as_array().unwrap().len(), 3);
    assert_eq!(h.job(&id).await["state"], "paused");
    assert_eq!(h.job(&id).await["downloaded"], 0);
    case("paused source capture and bounded native sample caching without HEAD/ETag");
    origin.change(|s| s.block = true);
    let payload = native_data(Mode::Native, "sample", 1);
    for offset in [17, payload.len() / 2 + 7, payload.len() - 80] {
        origin.change(|s| s.calls.clear());
        let reply = h
            .get(
                path,
                TOKEN,
                Some(&format!("bytes={offset}-{}", offset + 31)),
            )
            .await;
        assert_eq!(reply.status, 206);
        assert_eq!(reply.body, payload[offset..offset + 32]);
        assert_eq!(reply.header("x-fn-media-cache-kind"), "segment");
        assert_eq!(
            reply.header("content-range"),
            format!("bytes {offset}-{}/{}", offset + 31, payload.len())
        );
        assert_eq!(
            origin
                .snapshot()
                .calls
                .iter()
                .filter(|c| c.path == path)
                .map(|c| c.range.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["bytes=0-0"]
        );
    }
    let head = h
        .send(
            &h.proxy,
            path,
            Method::HEAD,
            &[("Authorization", TOKEN)],
            None,
        )
        .await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), payload.len().to_string());
    assert_eq!(
        h.get(path, TOKEN, Some("bytes=2097152-2097183"))
            .await
            .status,
        503
    );
    case(
        "cached head/middle/tail reads work when all origin reads except one-byte authorization are blocked",
    );
    let reply = h
        .send(
            &h.proxy,
            path,
            Method::GET,
            &[
                ("Authorization", TOKEN),
                ("Play-Link", "new-playback-session"),
                ("Range", "bytes=0-31"),
            ],
            None,
        )
        .await;
    assert_eq!(reply.status, 206);
    assert_eq!(reply.header("x-fn-media-cache"), "HIT");
    assert_eq!(reply.body, payload[..32]);
    case("new playback session token reuses the same authorized file cache");
    assert_eq!(
        h.send(
            &h.proxy,
            path,
            Method::GET,
            &[
                ("Authorization", TOKEN),
                ("Range", "bytes=0-31"),
                ("X-Fn-Media-Cache-Only", "1")
            ],
            None
        )
        .await
        .status,
        206
    );
    origin.change(|s| s.calls.clear());
    assert_eq!(
        h.send(
            &h.proxy,
            path,
            Method::GET,
            &[
                ("Authorization", TOKEN),
                ("Range", "bytes=2097152-2097183"),
                ("X-Fn-Media-Cache-Only", "1")
            ],
            None
        )
        .await
        .status,
        504
    );
    assert!(!origin.snapshot().calls.iter().any(|c| c.path == path));
    case("cache-only requests cannot fall back to a remote video body");
    origin.change(|s| s.allowed = false);
    assert_eq!(h.get(path, TOKEN, Some("bytes=0-31")).await.status, 401);
    origin.change(|s| {
        s.allowed = true;
        s.version = 2;
    });
    assert_eq!(h.get(path, TOKEN, Some("bytes=0-31")).await.status, 503);
    assert_eq!(
        h.get(path, "another-session", Some("bytes=0-31"))
            .await
            .status,
        503
    );
    case(
        "permission revocation, metadata version changes and other sessions cannot use stale segments",
    );
    origin.change(|s| s.block = false);
    h.api(&format!("/downloads/{id}/cache-samples"), Some(json!({})))
        .await;
    h.restart(false).await;
    origin.change(|s| s.block = true);
    assert_eq!(
        h.get(path, TOKEN, Some("bytes=0-31")).await.body,
        native_data(Mode::Native, "sample", 2)[..32]
    );
    case("sample cache and version metadata survive process restart");
    origin.change(|s| s.block = false);
    origin.interrupt("small");
    let small = h.native("small", TOKEN, false).await;
    h.wait_job(&small, "failed").await;
    origin.change(|s| s.calls.clear());
    h.command(&small, "resume").await;
    h.wait_job(&small, "complete").await;
    assert!(origin.snapshot().calls.iter().any(|c| {
        c.range
            .as_deref()
            .is_some_and(|r| r.starts_with("bytes=65536-"))
    }));
    origin.change(|s| s.block = true);
    let reply = h.get("/v/api/v1/media/range/small", TOKEN, None).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("x-fn-media-cache"), "HIT");
    assert_eq!(reply.body, native_data(Mode::Native, "small", 2));
    case(
        "complete native file resumes by metadata version and plays without HEAD or HTTP validators",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reindexed_files_match_during_playback_and_automatic_prefetch() {
    let origin = Origin::new(Mode::Catalog);
    let mut h = Harness::new(std::slice::from_ref(&origin.url)).await;
    h.login(TOKEN).await;
    h.policy(json!({"bytes_per_second":0,"cleanup_enabled":false}))
        .await;
    let old_one = h.native("old-one", TOKEN, false).await;
    let old_two = h.native("old-two", TOKEN, false).await;
    for id in [&old_one, &old_two] {
        h.wait_job(id, "complete").await;
    }
    let old_binding = json!({"guid":"old-item","title":"Before reindex","kind":"Episode","parent_guid":"old-season","season_number":1,"episode_number":2,"watched":false});
    h.db().execute("INSERT INTO managed_media(session_id,item_guid,item_json,media_guid,download_id,keep,manual_completed,completed_at)
                    SELECT id,'old-item',?1,'old-two',?2,1,1,123 FROM sessions LIMIT 1",
                   rusqlite::params![old_binding.to_string(), old_two]).unwrap();
    h.api(
        &format!("/downloads/{old_one}/cache-samples"),
        Some(json!({})),
    )
    .await;
    let path = "/v/api/v1/media/range/one";
    let only = [
        ("Authorization", TOKEN),
        ("Range", "bytes=7-22"),
        ("X-Fn-Media-Cache-Only", "1"),
    ];
    assert_eq!(
        h.send(&h.proxy, path, Method::GET, &only, None)
            .await
            .status,
        504
    );
    origin.change(|s| s.calls.clear());
    let reply = h.get(path, TOKEN, Some("bytes=7-22")).await;
    assert_eq!(reply.header("x-fn-media-cache"), "HIT");
    assert_eq!(reply.body, native_data(Mode::Catalog, "one", 1)[7..23]);
    let probes: Vec<_> = origin
        .snapshot()
        .calls
        .into_iter()
        .filter(|c| c.path == path)
        .map(|c| c.range.unwrap())
        .collect();
    assert_eq!(
        probes,
        [
            "bytes=0-65535",
            "bytes=229376-294911",
            "bytes=458752-524287",
            "bytes=0-0"
        ]
    );
    assert_eq!(h.job(&old_one).await["path"], path);
    let retired = "/v/api/v1/media/range/old-one";
    assert_eq!(
        h.send(&h.proxy, retired, Method::GET, &only, None)
            .await
            .status,
        504
    );
    assert_eq!(
        h.get(retired, TOKEN, Some("bytes=7-22"))
            .await
            .header("x-fn-media-cache"),
        "MISS"
    );
    assert_eq!(h.job(&old_one).await["path"], path);
    assert!(
        !std::fs::read_dir(h.cache(&old_one, "bin").parent().unwrap())
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "seg"))
    );
    h.policy(json!({"auto_prefetch":true,"prefetch_count":1,"prefetch_after_seconds":1,"scheduler_interval_seconds":1})).await;
    h.progress_at("one", 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    h.progress_at("one", 2).await;
    until("automatic prefetch reused cache", || async {
        h.api("/automation", None).await["managed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["item"]["guid"] == "two")
    })
    .await;
    let migrated = h.managed("two").await;
    assert_eq!(migrated["download_id"], old_two);
    assert_eq!(migrated["keep"], true);
    assert_eq!(migrated["completed_at"], 123);
    assert_eq!(h.job(&old_two).await["path"], "/v/api/v1/media/range/two");
    assert_eq!(h.db().query_row("SELECT COUNT(*) FROM managed_media WHERE item_guid='old-item' OR media_guid='old-two'", [], |r|r.get::<_,usize>(0)).unwrap(),0);

    assert_eq!(h.api("/downloads", None).await.as_array().unwrap().len(), 2);
    h.restart(false).await;
    origin.change(|s| {
        s.block = true;
        s.calls.clear();
    });
    assert_eq!(
        h.send(&h.proxy, path, Method::GET, &only, None)
            .await
            .header("x-fn-media-cache"),
        "HIT"
    );
    assert_eq!(
        h.get("/v/api/v1/media/range/two", TOKEN, Some("bytes=7-22"))
            .await
            .header("x-fn-media-cache"),
        "HIT"
    );
    assert!(
        origin
            .snapshot()
            .calls
            .iter()
            .filter(|c| c.path.contains("/media/range/"))
            .all(|c| c.range.as_deref() == Some("bytes=0-0"))
    );
    origin.change(|s| s.allowed = false);
    assert_eq!(h.get(path, TOKEN, Some("bytes=7-22")).await.status, 401);
    origin.change(|s| {
        s.allowed = true;
        s.block = false;
    });
    // Same size and equal head/tail, but different middle bytes.
    let different = h.queue(&["three"]).await.remove(0);
    assert_ne!(different, old_one);
    h.wait_job(&different, "complete").await;
    let ambiguous = h
        .get("/v/api/v1/media/range/old-three", TOKEN, Some("bytes=7-22"))
        .await;
    assert_ne!(ambiguous.header("x-fn-media-cache"), "HIT");
    h.command(&old_one, "delete").await;
    h.wait_job_absent(&old_one).await;
    assert_eq!(
        h.send(&h.proxy, path, Method::GET, &only, None)
            .await
            .status,
        504
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_file_matches_follow_account_and_version() {
    let origin = Origin::new(Mode::Recovery);
    let h = Harness::new(std::slice::from_ref(&origin.url)).await;
    h.login("old-session").await;
    let old = h.native("old-movie", "old-session", false).await;
    h.wait_job(&old, "complete").await;
    let path = "/v/api/v1/media/range/movie";
    let read = |token| h.get(path, token, Some("bytes=0-31"));
    assert_eq!(read("old-session").await.header("x-fn-media-cache"), "HIT");
    // Another authorized account shares the complete file without taking over its session.
    assert_eq!(
        read("other-account").await.header("x-fn-media-cache"),
        "HIT"
    );
    assert_eq!(h.api("/downloads", None).await.as_array().unwrap().len(), 1);
    origin.change(|s| {
        s.revoked_tokens.insert("other-account".into());
    });
    assert_eq!(read("other-account").await.status, 401);
    assert_eq!(read("old-session").await.header("x-fn-media-cache"), "HIT");
    origin.change(|s| s.version += 1);
    let late = h
        .get(
            "/v/api/v1/media/range/old-movie",
            "old-session",
            Some("bytes=0-31"),
        )
        .await;
    assert_eq!(late.header("x-fn-media-cache"), "MISS");
    assert_eq!(h.job(&old).await["path"], path);
    origin.change(|s| s.corrupt = true);
    let changed = read("old-session").await;
    assert_eq!(changed.header("x-fn-media-cache"), "MISS");
    assert_eq!(changed.body[0], b'x');
    origin.change(|s| s.calls.clear());
    assert_eq!(read("old-session").await.header("x-fn-media-cache"), "MISS");
    assert_eq!(
        origin
            .snapshot()
            .calls
            .iter()
            .filter(|c| c.path == path)
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previous_alias_becomes_the_only_binding_and_keeps_retention() {
    let origin = Origin::new(Mode::Catalog);
    let mut h = Harness::new(std::slice::from_ref(&origin.url)).await;
    h.login(TOKEN).await;
    h.policy(json!({"cleanup_enabled":false,"bytes_per_second":0}))
        .await;
    let reference = h.queue(&["one"]).await.remove(0);
    let fingerprint = h.wait_job(&reference, "complete").await["file_version"]
        .as_str()
        .unwrap()
        .to_owned();
    h.command(&reference, "delete").await;
    h.wait_job_absent(&reference).await;
    let old = h.native("old-one", TOKEN, false).await;
    h.wait_job(&old, "complete").await;
    let file = h.cache(&old, "bin");
    let modified = file.metadata().unwrap().modified().unwrap();
    let db = h.db();
    db.execute("INSERT INTO native_file_matches SELECT account_key,'one',?2,id,file_version,1 FROM downloads WHERE id=?1",
        rusqlite::params![old,fingerprint]).unwrap();
    let old_item = json!({"guid":"old-item","title":"Previous catalog item","kind":"Episode","parent_guid":"old-season","season_number":1,"episode_number":1,"watched":false});
    db.execute(
        "INSERT INTO managed_media(session_id,item_guid,item_json,media_guid,download_id,keep)
                SELECT id,'old-item',?1,'old-one',?2,1 FROM sessions LIMIT 1",
        rusqlite::params![old_item.to_string(), old],
    )
    .unwrap();
    h.restart(false).await;
    origin.change(|s| s.block = true);
    let cached_only = [
        ("Authorization", TOKEN),
        ("Range", "bytes=123-154"),
        ("X-Fn-Media-Cache-Only", "1"),
    ];
    let read = h
        .send(
            &h.proxy,
            "/v/api/v1/media/range/one",
            Method::GET,
            &cached_only,
            None,
        )
        .await;
    assert_eq!(read.header("x-fn-media-cache"), "HIT");
    assert_eq!(
        h.send(
            &h.proxy,
            "/v/api/v1/media/range/old-one",
            Method::GET,
            &cached_only,
            None
        )
        .await
        .status,
        504
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM native_file_matches", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM managed_media WHERE download_id=?1",
            [&old],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
    h.restart(false).await;
    assert_eq!(
        h.queue(&["one"]).await.as_slice(),
        std::slice::from_ref(&old)
    );
    assert_eq!(h.managed("one").await["keep"], true);
    assert_eq!(file.metadata().unwrap().modified().unwrap(), modified);
    assert_eq!(h.api("/downloads", None).await.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_configured_origins_links_verified_files_and_respects_deletion() {
    let primary = Origin::new(Mode::Catalog);
    let alternate = Origin::new(Mode::Catalog);
    let mut old = Harness::new(std::slice::from_ref(&primary.url)).await;
    old.login(TOKEN).await;
    let original = old.queue(&["one"]).await.remove(0);
    let reindexed = old.native("old-two", TOKEN, false).await;
    for id in [&original, &reindexed] {
        old.wait_job(id, "complete").await;
    }
    old.stop(false).await;
    let mut h = Harness::new(&[alternate.url.clone(), primary.url.clone()]).await;
    let profiles = json!({(primary.url.clone()):old.root().join("data"),(alternate.url.clone()):h.root().join("data")});
    std::fs::write(h.root().join("data-profiles.json"), profiles.to_string()).unwrap();
    h.restart(false).await;
    h.login(TOKEN).await;
    until("linked download appears after sign-in", || async {
        h.api("/automation", None).await["managed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["item"]["guid"] == "one")
    })
    .await;
    let id = h.managed("one").await["download_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(h.job(&id).await["state"], "complete");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            h.cache(&id, "bin").metadata().unwrap().ino(),
            old.cache(&original, "bin").metadata().unwrap().ino()
        );
    }
    let read = h
        .get("/v/api/v1/media/range/one", TOKEN, Some("bytes=4-14"))
        .await;
    assert_eq!(read.header("x-fn-media-cache"), "HIT");
    assert_eq!(read.body, native_data(Mode::Catalog, "one", 1)[4..15]);
    h.policy(json!({"auto_prefetch":true,"prefetch_after_seconds":0,"prefetch_count":1}))
        .await;
    h.progress_at("one", 10).await;
    until(
        "prefetch with a new media GUID reuses the other profile",
        || async {
            h.api("/automation", None).await["managed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["item"]["guid"] == "two")
        },
    )
    .await;
    let second = h.managed("two").await["download_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(h.job(&second).await["state"], "complete");
    let calls = alternate.snapshot().calls;
    assert!(
        calls
            .iter()
            .any(|r| r.path.ends_with("/two") && r.range.as_deref() == Some("bytes=0-65535"))
    );
    assert!(
        !calls
            .iter()
            .any(|r| r.path.ends_with("/two") && r.range.as_deref() == Some("bytes=0-"))
    );
    h.command(&id, "delete").await;
    h.wait_job_absent(&id).await;
    h.restart(false).await;
    h.login(TOKEN).await;
    assert_eq!(
        h.get("/v/api/v1/media/range/one", TOKEN, Some("bytes=0-5"))
            .await
            .header("x-fn-media-cache"),
        "MISS"
    );
    assert!(old.cache(&original, "bin").exists());
    let restored = h.queue(&["one"]).await.remove(0);
    assert_eq!(h.job(&restored).await["state"], "complete");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            h.cache(&restored, "bin").metadata().unwrap().ino(),
            old.cache(&original, "bin").metadata().unwrap().ino()
        );
    }
}
