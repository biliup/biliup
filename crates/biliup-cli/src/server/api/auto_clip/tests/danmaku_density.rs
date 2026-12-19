//! 弹幕密度曲线接口：读场次分段的弹幕 XML，不调用模型。

use super::*;

async fn add_session(pool: &ConnectionPool) -> i64 {
    let session: i64 = sqlx::query_scalar(
        "INSERT INTO stream_sessions (name, url, title, date, live_cover_path, started_at, ended_at)
         VALUES ('a', 'https://a', 't', '2026-09-24 00:00:00', '', 1000, 601000) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO segments (session_id, path, container, state, start_ms, end_ms, gap_before_ms)
         VALUES (?, '/nonexistent/a.flv', 'flv', 'finished', 0, 600000, 0)",
    )
    .bind(session)
    .execute(pool)
    .await
    .unwrap();
    session
}

#[test]
fn the_density_route_is_declared_in_the_policy() {
    let route = "/v1/sessions/{id}/danmaku-density";
    assert_eq!(
        RouteRequirement::of(&Method::GET, route, route),
        RouteRequirement::Permission(Permission::FileView)
    );
}

#[tokio::test]
async fn danmaku_density_is_read_from_the_xml() {
    let f = fixture(None).await;
    let session = add_session(&f.pool).await;
    let uri = format!("/v1/sessions/{session}/danmaku-density");
    let body = json_of(
        call(&f.app, Some(&f.viewer), "GET", &uri, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(body, json!({"density": null}), "没有弹幕文件");

    let xml = f._dir.path().join("a.xml");
    let comments: String = (0..30)
        .map(|i| format!("<d p=\"{}.5,1,25,0,1750000000,0,0,0\">哈哈</d>", 20 + i % 3))
        .collect();
    std::fs::write(&xml, format!("<i>{comments}</i>")).unwrap();
    sqlx::query("UPDATE segments SET danmaku_path = ? WHERE session_id = ?")
        .bind(xml.to_string_lossy().into_owned())
        .bind(session)
        .execute(&f.pool)
        .await
        .unwrap();
    let body = json_of(
        call(&f.app, Some(&f.viewer), "GET", &uri, None).await,
        StatusCode::OK,
    )
    .await;
    let density = &body["density"];
    assert_eq!(density["bucket_ms"], 10_000);
    assert_eq!(density["total"], 30);
    assert_eq!(density["counts"].as_array().unwrap().len(), 60);
    assert_eq!(density["counts"][2], 30);
    assert_eq!(density["peaks"][0]["samples"][0]["text"], "哈哈");

    let response = call(
        &f.app,
        Some(&f.viewer),
        "GET",
        "/v1/sessions/9999/danmaku-density",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn group_density_aligns_legacy_xml_against_each_real_source_origin() {
    let f = fixture(None).await;
    sqlx::query("INSERT INTO livestreamers(id,url,remark) VALUES(1,'https://a','a')")
        .execute(&f.pool)
        .await
        .unwrap();
    let first = add_session(&f.pool).await;
    let second = add_session(&f.pool).await;
    sqlx::query("UPDATE stream_sessions SET streamer_id=1 WHERE id IN (?,?)")
        .bind(first)
        .bind(second)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE stream_sessions SET started_at=700000,ended_at=1300000 WHERE id=?")
        .bind(second)
        .execute(&f.pool)
        .await
        .unwrap();
    for (id, name, unix) in [(first, "first", 2), (second, "second", 701)] {
        let video = f._dir.path().join(format!("{name}.flv"));
        std::fs::write(
            video.with_extension("xml"),
            format!("<i><d p=\"1.0,1,25,0,{unix},0,0,0\">comment</d></i>"),
        )
        .unwrap();
        sqlx::query("UPDATE segments SET path=? WHERE session_id=?")
            .bind(video.to_string_lossy().into_owned())
            .bind(id)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let group = crate::server::workbench::session_groups::create(&f.pool, &[first, second])
        .await
        .unwrap();
    let body = json_of(
        call(
            &f.app,
            Some(&f.viewer),
            "GET",
            &format!("/v1/sessions/{group}/danmaku-density"),
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(body["density"]["total"], 2);
    assert_eq!(body["density"]["counts"][0], 1);
    assert_eq!(body["density"]["counts"][70], 1);
}

#[tokio::test]
async fn finished_session_density_is_cached_while_live_session_updates_and_errors_are_scrubbed() {
    let f = fixture(None).await;

    // 1. Finished session caches computed density across repeated requests
    let ended = add_session(&f.pool).await;
    let ended_xml = f._dir.path().join("ended-cache.xml");
    std::fs::write(
        &ended_xml,
        "<i><d p=\"5.0,1,25,0,1750000000,0,0,0\">cached</d></i>",
    )
    .unwrap();
    sqlx::query("UPDATE segments SET danmaku_path = ? WHERE session_id = ?")
        .bind(ended_xml.to_string_lossy().into_owned())
        .bind(ended)
        .execute(&f.pool)
        .await
        .unwrap();
    let ended_uri = format!("/v1/sessions/{ended}/danmaku-density");
    let first = json_of(
        call(&f.app, Some(&f.viewer), "GET", &ended_uri, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(first["density"]["total"], 1);

    // Remove XML from disk without changing finished session metadata -> cache still serves result
    std::fs::remove_file(&ended_xml).unwrap();
    let second = json_of(
        call(&f.app, Some(&f.viewer), "GET", &ended_uri, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(second["density"]["total"], 1);

    // 2. Live (unfinished) session is NOT cached so new comments appear
    let live: i64 = sqlx::query_scalar(
        "INSERT INTO stream_sessions (name, url, title, date, live_cover_path, started_at, ended_at)
         VALUES ('live', 'https://a', 't', '2026-09-24 00:00:00', '', 1000, NULL) RETURNING id",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let live_xml = f._dir.path().join("live-stream.xml");
    std::fs::write(
        &live_xml,
        "<i><d p=\"1.0,1,25,0,1750000001,0,0,0\">one</d></i>",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO segments (session_id, path, danmaku_path, container, state, start_ms, end_ms, gap_before_ms)
         VALUES (?, '/nonexistent/live.flv', ?, 'flv', 'recording', 0, 60000, 0)",
    )
    .bind(live)
    .bind(live_xml.to_string_lossy().into_owned())
    .execute(&f.pool)
    .await
    .unwrap();
    let live_uri = format!("/v1/sessions/{live}/danmaku-density");
    let live_first = json_of(
        call(&f.app, Some(&f.viewer), "GET", &live_uri, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(live_first["density"]["total"], 1);
    std::fs::write(
        &live_xml,
        "<i><d p=\"1.0,1,25,0,1750000001,0,0,0\">one</d><d p=\"2.0,1,25,0,1750000002,0,0,0\">two</d></i>",
    )
    .unwrap();
    let live_second = json_of(
        call(&f.app, Some(&f.viewer), "GET", &live_uri, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(live_second["density"]["total"], 2);

    // 3. Raw SQLite errors are scrubbed from HTTP 500 responses
    let (status, Json(err)) =
        crate::server::api::danmaku_density::internal_error("no such table: stream_sessions");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_string(&err).unwrap();
    assert!(!body.contains("stream_sessions"), "{body}");
    assert!(!body.contains("no such table"), "{body}");
}
