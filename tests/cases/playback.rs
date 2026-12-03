use crate::support::origin::native_data;
use crate::support::*;
use reqwest::Method;
use serde_json::json;
use std::{fs, sync::atomic::Ordering, time::Duration};

async fn prefix(
    h: &Harness,
    origin: &Origin,
    guid: &str,
    generic: bool,
) -> (String, String, String) {
    let path = if generic {
        format!("/{guid}.mp4")
    } else {
        format!("/v/api/v1/media/range/{guid}")
    };
    let token = if generic { AUTH } else { TOKEN };
    origin.interrupt(if generic { &path } else { guid });
    let id = h.capture(&path, token, false).await;
    let job = h.wait_job(&id, "failed").await;
    assert!(
        job["downloaded"].as_u64().unwrap() > 0
            && job["downloaded"].as_u64().unwrap() < 8 * 1024 * 1024
    );
    h.command(&id, "cancel").await;
    (id, path, token.into())
}
async fn cache_only(h: &Harness, path: &str, token: &str, range: &str) -> Reply {
    h.send(
        &h.proxy,
        path,
        Method::GET,
        &[
            ("Authorization", token),
            ("Range", range),
            ("X-Fn-Media-Cache-Only", "1"),
        ],
        None,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_yield_only_to_origin_playback() {
    let origin = Origin::new(Mode::Task);
    let h = Harness::new(std::slice::from_ref(&origin.url)).await;
    h.policy(json!({
        "bytes_per_second": 0,
        "retry_max_attempts": 0,
        "playback_cooldown_seconds": 2
    }))
    .await;
    let (id, path, token) = prefix(&h, &origin, "prefetched", false).await;
    let downloaded = h.job(&id).await["downloaded"].as_u64().unwrap();
    assert_eq!(downloaded, 65536);
    until("playback cooldown after fixture setup", || async {
        h.api("/automation", None).await["downloads_yielding"] == false
    })
    .await;

    let cached = cache_only(&h, &path, &token, "bytes=0-31").await;
    assert_eq!(cached.header("x-fn-media-cache"), "HIT");
    let automation = h.api("/automation", None).await;
    assert_eq!(automation["playing"], true);
    assert_eq!(automation["downloads_yielding"], false);
    let before_playback = h.api("/stats", None).await["playback_totals"].clone();

    // Leave an old response open while the player extends the partial file.
    h.policy(json!({ "bytes_per_second": 1 })).await;
    h.command(&id, "resume").await;
    until("background request at the original offset", || async {
        origin
            .snapshot()
            .calls
            .iter()
            .any(|call| call.path == path && call.range.as_deref() == Some("bytes=65536-"))
    })
    .await;
    origin.hold();
    let partial = h
        .client
        .get(format!("{}{path}", h.proxy))
        .header("Authorization", &token)
        .header("Range", "bytes=0-1048575")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.headers()["x-fn-media-cache"], "PARTIAL");
    assert_eq!(h.api("/automation", None).await["downloads_yielding"], true);
    let job = h.wait_job(&id, "downloading").await;
    assert_eq!(job["downloaded"], downloaded);
    assert_eq!(job["bytes_per_second"], 0);
    assert_eq!(job["waiting_reason"], "playback");
    let cached_prefix = format!("11{}", "0".repeat(254));
    until(
        "coverage records only the transferred prefix while origin is held",
        || async { h.api("/stats", None).await["playback"][0]["read_coverage"] == cached_prefix },
    )
    .await;

    origin.release();
    assert_eq!(
        partial.bytes().await.unwrap().as_ref(),
        &native_data(Mode::Task, "prefetched", 1)[..1048576]
    );
    assert_eq!(h.api("/automation", None).await["downloads_yielding"], true);
    let stats = h.api("/stats", None).await;
    let playback_totals = &stats["playback_totals"];
    assert_eq!(
        stats["playback"][0]["read_coverage"],
        format!("11{}{}", "2".repeat(30), "0".repeat(224))
    );
    assert_eq!(
        playback_totals["local_bytes"].as_u64().unwrap(),
        before_playback["local_bytes"].as_u64().unwrap() + downloaded
    );
    assert_eq!(
        playback_totals["upstream_bytes"].as_u64().unwrap(),
        before_playback["upstream_bytes"].as_u64().unwrap() + 1048576 - downloaded
    );
    let job = h.job(&id).await;
    assert_eq!(job["downloaded"], 1048576);
    assert!(job["bytes_per_second"].as_u64().unwrap() > 0);
    assert!(job["waiting_reason"].is_null());
    let gap = h.get(&path, &token, Some("bytes=1048608-1048639")).await;
    assert_eq!(
        gap.body,
        native_data(Mode::Task, "prefetched", 1)[1048608..1048640]
    );
    assert_eq!(h.job(&id).await["downloaded"], 1048608);

    let adjacent = h.get(&path, &token, Some("bytes=1048576-1048607")).await;
    assert_eq!(
        adjacent.body,
        native_data(Mode::Task, "prefetched", 1)[1048576..1048608]
    );
    assert_eq!(h.job(&id).await["downloaded"], 1048640);
    let before_download = h.api("/stats", None).await;
    h.policy(json!({ "bytes_per_second": 0 })).await;
    h.wait_job(&id, "complete").await;
    let after_download = h.api("/stats", None).await;
    assert_eq!(
        after_download["playback_totals"],
        before_download["playback_totals"]
    );
    assert_eq!(
        after_download["playback"][0]["read_coverage"],
        before_download["playback"][0]["read_coverage"]
    );
    assert!(
        after_download["origin_bytes"].as_u64().unwrap()
            > before_download["origin_bytes"].as_u64().unwrap()
    );
    assert_eq!(
        fs::read(h.cache(&id, "bin")).unwrap(),
        native_data(Mode::Task, "prefetched", 1)
    );
    assert!(
        origin
            .snapshot()
            .calls
            .iter()
            .any(|call| { call.path == path && call.range.as_deref() == Some("bytes=1048640-") })
    );
    for range in ["bytes=65536-65567", "bytes=6553600-6553631"] {
        assert_eq!(
            cache_only(&h, &path, &token, range)
                .await
                .header("x-fn-media-cache"),
            "HIT"
        );
    }
    assert_eq!(
        h.api("/stats", None).await["playback"][0]["read_coverage"],
        format!(
            "111{}{}1{}",
            "2".repeat(30),
            "0".repeat(167),
            "0".repeat(55)
        )
    );
    assert_eq!(
        h.api("/automation", None).await["downloads_yielding"],
        false
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_controls_and_partial_playback() {
    let origin = Origin::new(Mode::Task);
    let mut h = Harness::new(std::slice::from_ref(&origin.url)).await;
    let mut policy=h.policy(json!({"bytes_per_second":0,"retry_max_attempts":0,"pause_during_playback":false,"scheduler_interval_seconds":1})).await;
    let (id, path, token) = prefix(&h, &origin, "prefix", false).await;
    let size = h.job(&id).await["downloaded"].as_u64().unwrap();
    origin.change(|s| s.block = true);
    let reply = cache_only(&h, &path, &token, "bytes=0-31").await;
    assert_eq!(reply.status, 206);
    assert_eq!(reply.header("x-fn-media-cache-kind"), "partial-file");
    assert_eq!(reply.body, native_data(Mode::Task, "prefix", 1)[..32]);
    assert_eq!(
        cache_only(
            &h,
            &path,
            &token,
            &format!("bytes={}-{}", size - 1, size + 31)
        )
        .await
        .status,
        504
    );
    origin.change(|s| s.block = false);
    let before = origin.snapshot().calls.len();
    let reply = h
        .get(
            &path,
            &token,
            Some(&format!("bytes={}-{}", size - 32, size + 31)),
        )
        .await;
    assert_eq!(reply.status, 206);
    assert_eq!(reply.header("x-fn-media-cache"), "PARTIAL");
    assert_eq!(
        reply.body,
        native_data(Mode::Task, "prefix", 1)[size as usize - 32..size as usize + 32]
    );
    assert!(
        origin.snapshot().calls[before..]
            .iter()
            .any(|c| c.path == path
                && c.range.as_deref() == Some(&format!("bytes={}-{}", size, size + 31)))
    );
    let reply = h.get(&path, &token, Some("bytes=0-")).await;
    assert_eq!(reply.status, 206);
    assert_eq!(reply.body, native_data(Mode::Task, "prefix", 1));
    assert_eq!(reply.header("x-fn-media-cache"), "PARTIAL");
    let stats = h.api("/stats", None).await;
    let row = stats["playback"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["download_id"] == id)
        .unwrap();
    assert!(
        row["local_bytes"].as_u64().unwrap() >= size && row["upstream_bytes"].as_u64().unwrap() > 0
    );
    assert!(!stats.to_string().contains(TOKEN));
    case(
        "native cached prefix, cross-boundary and open-ended ranges return exact bytes; only the missing suffix is fetched",
    );
    origin.change(|s| s.version = 2);
    assert_eq!(
        cache_only(&h, &path, &token, "bytes=0-31").await.status,
        504
    );
    origin.change(|s| {
        s.version = 1;
        s.allowed = false;
    });
    assert_eq!(
        cache_only(&h, &path, &token, "bytes=0-31").await.status,
        504
    );
    origin.change(|s| s.allowed = true);
    case("partial cache retains file-version and authorization checks");

    let (generic, gpath, gtoken) = prefix(&h, &origin, "generic", true).await;
    let size = h.job(&generic).await["downloaded"].as_u64().unwrap() as usize;
    let reply = h
        .get(
            &gpath,
            &gtoken,
            Some(&format!("bytes={}-{}", size - 8, size + 7)),
        )
        .await;
    assert_eq!(reply.status, 206);
    assert_eq!(reply.header("x-fn-media-cache"), "PARTIAL");
    assert_eq!(reply.body, data(8 * 1024 * 1024, None)[size - 8..size + 8]);
    origin.change(|s| s.etag = "\"changed\"".into());
    assert_eq!(
        cache_only(&h, &gpath, &gtoken, "bytes=0-7").await.status,
        504
    );
    origin.change(|s| s.etag = "\"v1\"".into());
    case("generic ETag-backed partial files follow the same range rules");

    let a = h.native("queue-a", TOKEN, true).await;
    let b = h.native("queue-b", TOKEN, true).await;
    let c = h.native("queue-c", TOKEN, true).await;
    h.command(&c, "first").await;
    h.command(&a, "down").await;
    let expected = vec![c.clone(), b.clone(), a.clone()];
    let order = h
        .api("/downloads", None)
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| {
            p["id"]
                .as_str()
                .filter(|id| expected.iter().any(|v| v == id))
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    assert_eq!(order, expected);
    h.stop(false).await;
    h.db()
        .execute(
            "UPDATE downloads SET state='queued' WHERE id IN (?1,?2,?3)",
            rusqlite::params![c, b, a],
        )
        .unwrap();
    policy["bytes_per_second"] = json!(128 * 1024);
    h.db()
        .execute(
            "UPDATE settings SET value=?1 WHERE key='automation_policy'",
            [policy.to_string()],
        )
        .unwrap();
    h.start().await;
    until("ordered download progress", || async {
        let j = h.job(&c).await;
        j["state"] == "downloading" && j["downloaded"].as_u64().unwrap() > 0
    })
    .await;
    let j = h.job(&c).await;
    assert!(j["bytes_per_second"].as_u64().unwrap() > 0 && !j["eta_seconds"].is_null());
    h.command(&c, "cancel").await;
    h.wait_job(&b, "downloading").await;
    h.command(&b, "cancel").await;
    h.command(&a, "cancel").await;
    h.restart(false).await;
    for id in &expected {
        assert_eq!(h.job(id).await["state"], "cancelled");
    }
    case(
        "queue order survives restart; speed and ETA are reported; cancellation does not auto-resume",
    );

    let (reset, reset_path, reset_token) = prefix(&h, &origin, "generation", false).await;
    origin.hold();
    let mut held = h
        .client
        .get(format!("{}{reset_path}", h.proxy))
        .header("Authorization", &reset_token)
        .header("Range", "bytes=0-1048575")
        .send()
        .await
        .unwrap();
    let first = held.chunk().await.unwrap().unwrap();
    assert!(origin.snapshot().held.load(Ordering::Relaxed));
    let original = native_data(Mode::Task, "generation", 1);
    origin.change(|s| s.version = 2);
    h.policy(json!({"bytes_per_second":0})).await;
    h.command(&reset, "resume").await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(fs::read(h.cache(&reset, "part")).unwrap()[0], original[0]);
    origin.release();
    let mut result = first.to_vec();
    result.extend(held.bytes().await.unwrap());
    assert_eq!(result, original[..1048576]);
    h.wait_job(&reset, "complete").await;
    assert_eq!(
        fs::read(h.cache(&reset, "bin")).unwrap(),
        native_data(Mode::Task, "generation", 2)
    );
    origin.change(|s| s.version = 1);
    case("resuming a replaced file waits for prior readers and never mixes file generations");

    origin.hold();
    let mut held = h
        .client
        .get(format!("{}{path}", h.proxy))
        .header("Authorization", &token)
        .header("Range", "bytes=0-1048575")
        .send()
        .await
        .unwrap();
    let first = held.chunk().await.unwrap().unwrap();
    assert!(origin.snapshot().held.load(Ordering::Relaxed));
    h.command(&id, "delete").await;
    assert_eq!(h.job(&id).await["state"], "deleting");
    assert!(h.cache(&id, "part").exists());
    h.policy(json!({"incognito":true})).await;
    h.policy(json!({"incognito":false})).await;
    origin.release();
    let mut result = first.to_vec();
    result.extend(held.bytes().await.unwrap());
    assert_eq!(result, native_data(Mode::Task, "prefix", 1)[..1048576]);
    assert!(
        !h.api("/stats", None).await["playback"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["download_id"] == id)
    );
    h.wait_job_absent(&id).await;
    assert!(!h.cache(&id, "part").exists());
    case(
        "deleting during playback waits for readers, then removes the local bytes without corrupting the response",
    );
    h.policy(json!({"incognito":true})).await;
    assert_eq!(h.api("/stats", None).await["playback"], json!([]));
    h.get(&gpath, &gtoken, Some("bytes=0-15")).await;
    assert_eq!(h.api("/stats", None).await["playback"], json!([]));
    case("incognito clears and suppresses per-media playback measurements");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_play_caches_requested_ranges_and_preempts_other_downloads() {
    let origin = Origin::new(Mode::Recovery);
    let mut h = Harness::new(std::slice::from_ref(&origin.url)).await;
    let token = "old-session";
    let path = "/v/api/v1/media/range/one";
    let data = native_data(Mode::Recovery, "one", 1);
    h.policy(json!({"auto_prefetch":false,"bytes_per_second":4096,"playback_cooldown_seconds":3}))
        .await;
    let other = h.native("other-one", token, false).await;
    h.wait_job(&other, "downloading").await;
    let info = h
        .send(
            &h.proxy,
            "/v/api/v1/play/info",
            Method::POST,
            &[
                ("Authorization", token),
                ("Content-Type", "application/json"),
            ],
            Some(r#"{"item_guid":"one","media_guid":"one"}"#),
        )
        .await;
    assert_eq!(info.json()["code"], 0);
    assert_eq!(
        h.get(path, token, Some("bytes=0-63")).await.body,
        data[..64]
    );
    let id = h.managed("one").await["download_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(h.job(&id).await["downloaded"], 64);
    assert_eq!(
        h.get(path, token, Some("bytes=40000-40127")).await.body,
        data[40000..40128]
    );
    assert_eq!(
        h.get(path, token, Some("bytes=40064-40255")).await.body,
        data[40064..40256]
    );
    assert_eq!(h.job(&id).await["downloaded"], 320);
    h.wait_job(&other, "queued").await;
    h.wait_job(&id, "downloading").await;
    assert_eq!(
        cache_only(&h, path, token, "bytes=40000-40255").await.body,
        data[40000..40256]
    );
    assert_eq!(
        cache_only(&h, path, token, "bytes=64-127").await.status,
        504
    );
    h.command(&other, "pause").await;
    h.command(&id, "pause").await;
    h.restart(false).await;
    assert_eq!(
        cache_only(&h, path, token, "bytes=40000-40255").await.body,
        data[40000..40256]
    );
    assert_eq!(
        cache_only(&h, path, token, "bytes=64-127").await.status,
        504
    );
    h.policy(json!({"bytes_per_second":0})).await;
    h.command(&id, "resume").await;
    h.wait_job(&id, "complete").await;
    assert_eq!(fs::read(h.cache(&id, "bin")).unwrap(), data);
    let calls = origin.snapshot().calls;
    assert!(
        calls
            .iter()
            .any(|c| c.path == path && c.range.as_deref() == Some("bytes=64-39999"))
    );
    assert!(
        calls
            .iter()
            .any(|c| c.path == path && c.range.as_deref() == Some("bytes=40256-"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toggling_playback_priority_can_preempt_a_pending_upstream_request() {
    let origin = Origin::new(Mode::Recovery);
    let h = Harness::new(std::slice::from_ref(&origin.url)).await;
    let token = "old-session";
    h.policy(json!({"pause_during_playback":false,"playback_cooldown_seconds":3}))
        .await;
    origin.hold();
    origin.change(|s| {
        s.slow.insert("/v/api/v1/media/range/other-one".into());
    });
    let old = h.native("other-one", token, false).await;
    until(
        "background request is waiting for response headers",
        || async { origin.snapshot().held.load(Ordering::Relaxed) },
    )
    .await;
    let path = "/v/api/v1/media/range/one";
    let info = h
        .send(
            &h.proxy,
            "/v/api/v1/play/info",
            Method::POST,
            &[
                ("Authorization", token),
                ("Content-Type", "application/json"),
            ],
            Some(r#"{"item_guid":"one","media_guid":"one"}"#),
        )
        .await;
    assert_eq!(info.json()["code"], 0);
    h.get(path, token, Some("bytes=800-899")).await;
    let current = h.managed("one").await["download_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(h.job(&current).await["downloaded"], 100);
    assert_eq!(h.job(&current).await["state"], "queued");
    assert_eq!(h.job(&old).await["state"], "downloading");
    h.policy(json!({"pause_during_playback":true})).await;
    h.get(path, token, Some("bytes=0-31")).await;
    h.wait_job(&old, "queued").await;
    h.wait_job(&current, "downloading").await;
    assert_eq!(h.job(&current).await["downloaded"], 132);
    origin.release();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_player_can_cache_after_setup_was_missed_and_delete_is_respected() {
    let origin = Origin::new(Mode::Catalog);
    let h = Harness::new(std::slice::from_ref(&origin.url)).await;
    h.login(TOKEN).await;
    h.policy(
        json!({"auto_prefetch":false,"scheduler_interval_seconds":1,"playback_cooldown_seconds":3}),
    )
    .await;
    h.progress_at("one", 120).await;
    until(
        "restore current media identity from the progress report",
        || async {
            origin
                .snapshot()
                .calls
                .iter()
                .any(|c| c.path == "/v/api/v1/play/info")
        },
    )
    .await;
    let path = "/v/api/v1/media/range/one";
    until("capture range after player reconnect", || async {
        h.get(path, TOKEN, Some("bytes=1024-1055")).await;
        !h.api("/downloads", None)
            .await
            .as_array()
            .unwrap()
            .is_empty()
    })
    .await;
    let id = h.managed("one").await["download_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(h.job(&id).await["downloaded"], 32);
    h.command(&id, "delete").await;
    h.wait_job_absent(&id).await;
    assert_eq!(h.get(path, TOKEN, Some("bytes=0-31")).await.status, 206);
    assert!(
        h.api("/downloads", None)
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
}
