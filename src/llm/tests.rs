use super::*;
use axum::{http::HeaderMap, routing::post, Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn analyzer(settings: &[(&str, &str)]) -> Result<LLMAnalyzer> {
    LLMAnalyzer::configure(|name| {
        settings
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    })
}

#[test]
fn claude_default_keeps_the_original_request_and_cache() -> Result<()> {
    let llm = analyzer(&[("ANTHROPIC_API_KEY", "test"), ("LLM_API_KEY", "unused")])?;
    let req = llm.request("hello").build()?;
    assert_eq!(req.url().as_str(), "https://api.anthropic.com/v1/messages");
    assert_eq!(req.headers()["x-api-key"], "test");
    assert!(!req.headers().contains_key("authorization"));
    assert_eq!(llm.model, "claude-sonnet-4-20250514");
    assert_eq!(llm.analysis_key("a", "b"), cache_key_multi(&["a", "b"]));
    Ok(())
}

#[test]
fn bad_config_does_not_fall_back_to_a_paid_provider() {
    assert!(analyzer(&[]).is_err());
    assert!(analyzer(&[("LLM_PROVIDER", "typo"), ("ANTHROPIC_API_KEY", "unused")]).is_err());
    assert!(analyzer(&[("LLM_PROVIDER", "openai")]).is_err());
    for base in [
        "http://example.org/v1",
        "https://user@localhost/v1",
        "https://example.org/?q=x",
        "file:///tmp",
    ] {
        assert!(analyzer(&[
            ("LLM_PROVIDER", "openai"),
            ("OPENAI_API_BASE", base),
            ("LLM_MODEL", "x")
        ])
        .is_err());
    }
}

#[test]
fn hosted_chat_uses_only_the_dedicated_key() -> Result<()> {
    let llm = analyzer(&[
        ("LLM_PROVIDER", "openai"),
        ("OPENAI_API_BASE", "https://example.org/prefix/v1/"),
        ("LLM_MODEL", "m"),
        ("LLM_API_KEY", "test"),
        ("OPENAI_API_KEY", "unused"),
    ])?;
    let other = analyzer(&[
        ("LLM_PROVIDER", "openai"),
        ("OPENAI_API_BASE", "https://example.org/other/v1"),
        ("LLM_MODEL", "m"),
    ])?;
    assert_ne!(llm.analysis_key("a", "b"), other.analysis_key("a", "b"));
    let req = llm.request("text").build()?;
    assert_eq!(
        req.url().as_str(),
        "https://example.org/prefix/v1/chat/completions"
    );
    assert_eq!(req.headers()["authorization"], "Bearer test");
    assert!(!req.headers().contains_key("x-api-key"));
    Ok(())
}

#[tokio::test]
async fn keyless_analysis_cache_is_scoped_to_the_model() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let requests = Arc::new(Mutex::new(vec![]));
    let log = requests.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(data): Json<Value>| {
            let log = log.clone();
            async move {
                assert!(!headers.contains_key("authorization"));
                assert!(!headers.contains_key("x-api-key"));
                let mut calls = log.lock().unwrap();
                calls.push(data);
                let content = if calls.len() == 2 {
                    "Résumé"
                } else {
                    r#"{"key_facts":["Liège"],"quotes":[]}"#
                };
                Json(json!({"choices":[{"message":{"content":content}}]}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let local = |model| {
        analyzer(&[
            ("LLM_PROVIDER", "local"),
            ("OPENAI_API_BASE", &base),
            ("LLM_MODEL", model),
            ("OPENAI_API_KEY", "unused"),
        ])
    };
    let llm = local("first")?;
    let dir = tempfile::tempdir()?;
    let cache = CacheManager::new(dir.path().to_owned());
    let page = ScrapedPage {
        url: "https://example.org".into(),
        title: "Test".into(),
        content: "文 🌍".repeat(800),
        word_count: 800,
    };
    let source = llm.analyze_page(&page, "q", &cache).await?;
    assert_eq!(source.key_facts, ["Liège"]);
    llm.analyze_page(&page, "q", &cache).await?;
    assert_eq!(llm.synthesize("q", &[source]).await?, "Résumé");
    local("second")?.analyze_page(&page, "q", &cache).await?;
    server.abort();
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["model"], "first");
    assert!(calls[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains(&page.content));
    assert_eq!(calls[2]["model"], "second");
    Ok(())
}

#[tokio::test]
async fn provider_errors_are_not_replayed_or_echoed() -> Result<()> {
    use axum::http::StatusCode;
    use axum::response::Redirect;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = Router::new()
        .route(
            "/redirect/chat/completions",
            post(|| async { Redirect::temporary("/other") }),
        )
        .route(
            "/other",
            post(|| async { Json(json!({"choices":[{"message":{"content":"wrong server"}}]})) }),
        )
        .route(
            "/error/chat/completions",
            post(|| async { (StatusCode::TOO_MANY_REQUESTS, "private details") }),
        )
        .route(
            "/empty/chat/completions",
            post(|| async { Json(json!({"choices":[]})) }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (path, expected) in [("redirect", "307"), ("error", "429"), ("empty", "no text")] {
        let llm = analyzer(&[
            ("LLM_PROVIDER", "openai"),
            ("OPENAI_API_BASE", &format!("{base}/{path}")),
            ("LLM_MODEL", "first"),
        ])?;
        let error = llm.complete("hello").await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("private details"));
    }
    server.abort();
    Ok(())
}
