//! Live end-to-end verification of Memory System v2 + H1 `sessionPrefix` Prompt Cache
//! against a real LLM provider configured in `~/.astrcode/config.toml` (e.g. DeepSeek).
//!
//! Run explicitly with an isolated `ASTRCODE_HOME_DIR` so real user state is untouched:
//! ```text
//! ASTRCODE_HOME_DIR=<temp> ASTRCODE_LIVE_SOURCE_CONFIG=~/.astrcode/config.toml \
//!   cargo test -p astrcode-server --test memory_v2_live_cache -- --ignored --nocapture
//! ```

use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use astrcode_server::{
    bootstrap::{BootstrapOptions, RuntimeApp, bootstrap_with},
    http::router as app_router,
};
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn request_json(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let req = if let Some(payload) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        builder
            .body(Body::from(payload.to_string()))
            .expect("build json request")
    } else {
        builder.body(Body::empty()).expect("build empty request")
    };
    let resp = app.clone().oneshot(req).await.expect("oneshot request");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    let val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
    (status, val)
}

async fn read_cursor_u64(app: &Router, session_id: &str) -> u64 {
    let uri = format!("/api/sessions/{session_id}/conversation/state");
    let (status, body) = request_json(app, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "conversation/state failed: {body}");
    body["cursor"]["value"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

async fn wait_turn_complete(
    app: &Router,
    session_id: &str,
    prev_cursor: u64,
    timeout: Duration,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    let uri = format!("/api/sessions/{session_id}/conversation/state");
    loop {
        let (status, body) = request_json(app, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "conversation/state failed: {body}");
        let phase = body["control"]["phase"].as_str().unwrap_or("");
        let cur = body["cursor"]["value"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if phase == "idle" && cur >= prev_cursor + 2 {
            return body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for turn on {session_id} (prev_cursor={prev_cursor}, last={body})"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore = "live LLM verification against configured provider in ~/.astrcode/config.toml"]
async fn live_h1_session_prefix_extraction_hits_prompt_cache_and_persists_memories() {
    let source_config = std::env::var_os("ASTRCODE_LIVE_SOURCE_CONFIG")
        .map(PathBuf::from)
        .expect("set ASTRCODE_LIVE_SOURCE_CONFIG to the source config.toml path");
    let home_dir = PathBuf::from(std::env::var_os("ASTRCODE_HOME_DIR").expect(
        "set ASTRCODE_HOME_DIR to an isolated temporary directory so real user state is untouched",
    ));
    let root = tempfile::tempdir().expect("create isolated tempdir");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");
    // Place config.toml inside isolated `$ASTRCODE_HOME_DIR/.astrcode/config.toml` and pass
    // `config_path: None` so `bootstrap_with` uses the real `FileSystemSessionRepository`
    // (not `InMemoryEventStore`) while leaving the user's real `~/.astrcode/` untouched.
    let dot_astrcode = home_dir.join(".astrcode");
    fs::create_dir_all(&dot_astrcode).expect("create isolated .astrcode dir");
    fs::copy(&source_config, dot_astrcode.join("config.toml")).expect("copy source config.toml");

    let _log_guard = astrcode_infra::log::init_with(astrcode_infra::log::LogOptions {
        file_enabled: false,
        ..astrcode_infra::log::LogOptions::default()
    });

    let runtime = Arc::new(
        bootstrap_with(BootstrapOptions {
            config_path: None,
            working_dir: Some(workspace.clone()),
            ..Default::default()
        })
        .await
        .expect("bootstrap_with should succeed with real provider config"),
    );
    let app = app_router(RuntimeApp::new(Arc::clone(&runtime)));

    // Enable memory v2 with fast 5s idle sweep and H1 session prefix extraction (`extractionModel="session"`).
    let potion_dir = std::env::var("ASTRCODE_LIVE_POTION_DIR").ok();
    let mut mem_patch = json!({
        "enabled": true,
        "extractionModel": "session",
        "autoExtract": true,
        "idleExtractSecs": 5,
        "prefixCacheTtlSecs": 240,
        "l2AutoRecall": true,
    });
    if let Some(dir) = potion_dir {
        mem_patch["embedding"] = json!({
            "mode": "local",
            "localModelDir": dir,
        });
    } else {
        mem_patch["embedding"] = json!({ "mode": "none" });
    }
    let (cfg_status, cfg_body) = request_json(
        &app,
        Method::POST,
        "/api/extensions/astrcode.memory/config",
        Some(mem_patch),
    )
    .await;
    assert_eq!(
        cfg_status,
        StatusCode::OK,
        "enable memory v2 failed: {cfg_body}"
    );
    println!("=== Memory v2 config applied ===\n{cfg_body}");

    // 1. Create a real coding session (full system prompt + coding/memory tools -> large prefix).
    let (create_status, created) =
        request_json(&app, Method::POST, "/api/sessions", Some(json!({}))).await;
    assert!(
        create_status.is_success(),
        "create session failed ({create_status}): {created}"
    );
    let session_id = created["sessionId"]
        .as_str()
        .expect("sessionId present")
        .to_owned();
    println!("=== Created live session: {session_id} ===");

    // 2. Turn 1: provide durable owner & project facts (and ask model NOT to call tools so turn is fast).
    let c0 = read_cursor_u64(&app, &session_id).await;
    let turn1 = "你好，请不要调用任何工具，直接用简短中文回复确认以下三条信息：\n\
        1. 我叫林舟，平时在杭州工作，回复请务必保持简洁中文，包管理器一律用 pnpm。\n\
        2. 本项目里我们统一决定：所有数据库迁移必须只进不退（forward-only），并且永远禁止自动执行 git push。\n\
        3. 我女儿叫小满，下周二 2026-12-15 要参加幼儿园钢琴汇报演出。";
    let (p1_status, p1_body) = request_json(
        &app,
        Method::POST,
        &format!("/api/sessions/{session_id}/prompt"),
        Some(json!({ "text": turn1 })),
    )
    .await;
    assert!(
        p1_status.is_success(),
        "turn 1 submit failed ({p1_status}): {p1_body}"
    );
    let state1 = wait_turn_complete(&app, &session_id, c0, Duration::from_secs(90)).await;
    let c1 = state1["cursor"]["value"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let ev1 = runtime
        .event_store()
        .replay_events_active_or_recycled(&astrcode_core::types::SessionId::new(&session_id))
        .await
        .expect("replay turn 1 events");
    let has_assistant_1 = ev1.iter().any(|e| {
        serde_json::to_value(&e.payload)
            .ok()
            .and_then(|v| {
                v.get("type")
                    .and_then(Value::as_str)
                    .map(|s| s == "assistant_message")
            })
            .unwrap_or(false)
    });
    assert!(
        has_assistant_1,
        "Turn 1 must complete with a real assistant_message from provider (events={:?})",
        ev1.iter()
            .map(|e| (e.seq, serde_json::to_string(&e.payload).unwrap_or_default()))
            .collect::<Vec<_>>()
    );
    println!(
        "=== Turn 1 completed with real LLM reply (cursor={c1}, events={}) ===",
        ev1.len()
    );

    // 3. Turn 2: brief follow-up so session prefix is warm on DeepSeek KV cache.
    let turn2 = "请不要调用任何工具，用一句话确认：如果发现设计文档链接，我们约定统一放在飞书文档 https://feishu.cn/docs/astrcode-mem-v2 。";
    let (p2_status, p2_body) = request_json(
        &app,
        Method::POST,
        &format!("/api/sessions/{session_id}/prompt"),
        Some(json!({ "text": turn2 })),
    )
    .await;
    assert!(
        p2_status.is_success(),
        "turn 2 submit failed ({p2_status}): {p2_body}"
    );
    let state2 = wait_turn_complete(&app, &session_id, c1, Duration::from_secs(90)).await;
    let c2 = state2["cursor"]["value"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    println!("=== Turn 2 completed (cursor={c2}) ===");

    // 4. Wait for Memory v2 idle sweep (5s idle + LLM extraction) to run H1 session_prefix extraction!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let overview = loop {
        let (st_status, body) = request_json(
            &app,
            Method::GET,
            "/api/extensions/astrcode.memory/overview",
            None,
        )
        .await;
        assert_eq!(
            st_status,
            StatusCode::OK,
            "overview endpoint failed: {body}"
        );
        let runs = body["extraction7d"]["runCount"].as_u64().unwrap_or(0);
        if runs >= 1 {
            break body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for idle extraction run (last overview={body})"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    println!(
        "=== Live Memory v2 Overview ===\n{}",
        serde_json::to_string_pretty(&overview).unwrap()
    );

    let (rec_status, records_body) = request_json(
        &app,
        Method::GET,
        "/api/extensions/astrcode.memory/records?limit=50",
        None,
    )
    .await;
    assert_eq!(rec_status, StatusCode::OK);
    println!(
        "=== Extracted Records ===\n{}",
        serde_json::to_string_pretty(&records_body).unwrap()
    );

    let (prof_status, prof_body) = request_json(
        &app,
        Method::GET,
        "/api/extensions/astrcode.memory/profiles?scope=owner",
        None,
    )
    .await;
    assert_eq!(prof_status, StatusCode::OK);
    println!(
        "=== Owner L1 Profile ===\n{}",
        serde_json::to_string_pretty(&prof_body).unwrap()
    );

    let (dbg_status, dbg_body) = request_json(
        &app,
        Method::POST,
        "/api/extensions/astrcode.memory/recall/debug",
        Some(
            json!({ "scopes": ["owner"], "query": "林舟用什么包管理器，女儿叫什么？", "limit": 8 }),
        ),
    )
    .await;
    assert_eq!(dbg_status, StatusCode::OK);
    println!(
        "=== Live Recall Debug ===\n{}",
        serde_json::to_string_pretty(&dbg_body).unwrap()
    );

    // Dump raw extraction_runs rows from SQLite for full visibility.
    let db_path = PathBuf::from(std::env::var_os("ASTRCODE_HOME_DIR").expect("ASTRCODE_HOME_DIR"))
        .join("extension_data")
        .join("astrcode.memory")
        .join("memory.db");
    if let Ok(conn) =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        && let Ok(mut stmt) = conn.prepare(
            "SELECT id, trigger, input_tokens, cached_tokens, output_tokens, ops_applied, ops_dropped, error FROM extraction_runs",
        )
    {
        let rows = stmt
            .query_map([], |r| {
                Ok(format!(
                    "id={} trigger={} in={:?} cached={:?} out={:?} applied={} dropped={} err={:?}",
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })
            .expect("query extraction_runs");
        for row in rows.flatten() {
            println!("=== SQLITE extraction_run: {row} ===");
        }
    }

    // Core assertions: extraction succeeded, recorded real token usage & prompt cache hit!
    let total_input = overview["extraction7d"]["inputTokens"]
        .as_u64()
        .unwrap_or(0);
    let total_cached = overview["extraction7d"]["cachedTokens"]
        .as_u64()
        .unwrap_or(0);
    let cache_rate = overview["extraction7d"]["cacheHitRate"]
        .as_f64()
        .unwrap_or(0.0);
    let rec_count = records_body["records"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);
    println!(
        "=== LIVE H1 SUMMARY: input_tokens={total_input}, cached_tokens={total_cached}, cache_hit_rate={:.1}%, extracted_records={rec_count} ===",
        cache_rate * 100.0
    );

    assert!(total_input > 0, "expected real input_tokens > 0");
    assert!(rec_count > 0, "expected at least 1 extracted record");
    assert!(
        total_cached > 0,
        "expected H1 sessionPrefix extraction to hit provider prompt cache (cached_tokens=0, overview={overview})"
    );
    assert!(
        cache_rate >= 0.50,
        "expected warm H1 sessionPrefix cache_hit_rate >= 50%, got {:.1}% (in={total_input}, cached={total_cached})",
        cache_rate * 100.0
    );

    // 5. Verify Session 2 in the same workspace automatically receives L1 Owner + Project profiles!
    let (s2_status, s2_created) =
        request_json(&app, Method::POST, "/api/sessions", Some(json!({}))).await;
    assert!(
        s2_status.is_success(),
        "create session 2 failed: {s2_created}"
    );
    let session2_id = s2_created["sessionId"]
        .as_str()
        .expect("session2 id")
        .to_owned();
    let s2_model = runtime
        .event_store()
        .session_read_model_active_or_recycled(&astrcode_core::types::SessionId::new(&session2_id))
        .await
        .expect("load session 2 read model");
    let sys_prompt = &s2_model.system_prompt.text;
    assert!(
        sys_prompt.contains("<memory>")
            && sys_prompt.contains("## Owner Profile")
            && sys_prompt.contains("## Project Profile"),
        "expected Session 2 system prompt to inject both Owner and Project L1 profiles"
    );
    println!(
        "=== Session 2 L1 Prompt Injection Verified (len={} chars) ===",
        sys_prompt.len()
    );

    // Cleanly shut down runtime before tempdir drops (important on Windows for SQLite handles).
    for error in runtime.extension_runner().shutdown().await {
        eprintln!("extension shutdown note: {error}");
    }
}
