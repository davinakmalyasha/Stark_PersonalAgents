//! `websearch` tool — a port of upstream
//! `packages/core/src/tool/plugin/websearch.ts` over the
//! stark-store websearch registry (MIT, OpenCode authors).
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/tool/plugin/websearch.ts):
//! - Permission assertions ride the broker form (the consent
//!   question) instead of the permission service; subagents
//!   auto-decline like `ask_user_question`.
//! - Provider progress reporting (`onProvider`) is not emitted.

use serde_json::{Value, json};

use stark_tools::{ToolErrorClass, ToolOutcome};

use crate::RunContext;

/// Upstream `NO_RESULTS`.
pub const NO_RESULTS: &str = "No search results found. Please try a different query.";

pub fn websearch_description() -> String {
    let year = chrono::Datelike::year(&chrono::Utc::now());
    format!(
        "Search the web using the user's selected search integration. Use this for current information beyond knowledge cutoff.\n\nThe current year is {year}. Use this year when searching for recent information or current events."
    )
}

/// Dynamic tool spec (upstream registers pinned under full codemode,
/// plain otherwise — Stark pushes it into run specs when a provider
/// could be available; dispatch enforces selection).
pub fn websearch_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "websearch",
            "description": websearch_description(),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Websearch query"}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }
    })
}

pub fn push_websearch_spec(specs: &mut Vec<Value>) {
    if !specs
        .iter()
        .any(|spec| spec["function"]["name"] == "websearch")
    {
        specs.push(websearch_spec());
    }
}

fn selected(answers: &[Value], id: &str) -> Option<String> {
    let answer = answers
        .iter()
        .find(|answer| answer.get("id").and_then(Value::as_str) == Some(id))?;
    let selected = answer.get("selected")?.as_array()?;
    selected.iter().find_map(|item| match item {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => object
            .get("text")
            .or_else(|| object.get("label"))
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    })
}

/// Formats results (upstream tool content mapping).
pub fn format_results(results: &[stark_store::websearch::SearchResult]) -> String {
    if results.is_empty() {
        return NO_RESULTS.to_string();
    }
    results
        .iter()
        .map(|hit| {
            let title = hit.title.as_deref().unwrap_or(&hit.url);
            let published = hit
                .published
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|time| {
                    format!(
                        "\nPublished: {}",
                        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    )
                })
                .unwrap_or_default();
            let content = hit
                .content
                .as_ref()
                .filter(|content| !content.is_empty())
                .map(|content| format!("\n\n{content}"))
                .unwrap_or_default();
            format!("## [{title}]({}){published}{content}", hit.url)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn search_failure(query: &str, error: &stark_store::websearch::WebSearchError) -> ToolOutcome {
    let fallback = format!("Unable to search the web for {query}");
    let message = if error.tool_error {
        format!("Web search failed: {}", error.message)
    } else {
        match (error.status, error.provider_id.as_deref()) {
            (Some(402), Some("opencode")) => {
                "OpenCode Web Search requires payment (HTTP 402). Check workspace credits in Console → Settings → Billing or choose another websearch.provider."
                    .to_string()
            }
            (Some(429), _) => "Web search rate limited (HTTP 429)".to_string(),
            (Some(401), _) => "Web search authentication failed (HTTP 401)".to_string(),
            (Some(status), _) => format!("Web search request failed (HTTP {status})"),
            (None, _) => fallback.clone(),
        }
    };
    let mut outcome = ToolOutcome::err(message);
    if let Some(provider) = &error.provider_id {
        outcome = outcome.with_metadata(json!({"provider": provider}));
    }
    outcome
}

/// The `websearch` tool (upstream plugin execute).
pub async fn websearch_tool(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if query.is_empty() {
        return ToolOutcome::err_class(ToolErrorClass::Args, "Error: websearch requires query");
    }
    let store = &ctx.store;
    // ProviderRequired path: consent form (upstream lock + default
    // re-check omitted — single-threaded dispatch serializes per run).
    let run_search = |provider: Option<String>| async move {
        stark_store::websearch::query(store, query, provider.as_deref(), Some(&ctx.chat_id)).await
    };
    match run_search(None).await {
        Ok((provider_id, results)) => finish(query, provider_id, &results),
        Err(error) => {
            let required = error.message.contains("a web search provider is required")
                && error.provider_id.is_none();
            if !required {
                return search_failure(query, &error);
            }
            consent_and_search(ctx, query).await
        }
    }
}

fn finish(
    _query: &str,
    provider_id: String,
    results: &[stark_store::websearch::SearchResult],
) -> ToolOutcome {
    let output: Vec<Value> = results
        .iter()
        .map(|hit| {
            let mut entry = json!({"url": hit.url});
            if let Some(title) = &hit.title {
                entry["title"] = json!(title);
            }
            if let Some(content) = &hit.content {
                entry["content"] = json!(content);
            }
            if let Some(published) = hit.published {
                entry["published"] = json!(published);
            }
            entry
        })
        .collect();
    ToolOutcome::ok(format_results(results))
        .with_metadata(json!({"provider": provider_id, "results": output}))
}

async fn consent_and_search(ctx: &RunContext, query: &str) -> ToolOutcome {
    if ctx.depth > 0 {
        return ToolOutcome::err_class(
            ToolErrorClass::Blocked,
            "[BLOCKED] Subagents run non-interactively; ask the parent to resolve this.",
        );
    }
    if stark_store::websearch::default_provider(&ctx.store)
        .await
        .is_some()
    {
        // A default appeared between failure and consent (upstream
        // re-checks `websearch.default()` inside the lock).
        return match stark_store::websearch::query(&ctx.store, query, None, Some(&ctx.chat_id))
            .await
        {
            Ok((provider_id, results)) => finish(query, provider_id, &results),
            Err(error) => search_failure(query, &error),
        };
    }
    let providers = stark_store::websearch::providers();
    let Some(first) = providers.first().cloned() else {
        return ToolOutcome::err_class(
            ToolErrorClass::Tool,
            format!("Unable to search the web for {query}"),
        );
    };
    let names: Vec<String> = providers
        .iter()
        .map(|provider| provider["name"].as_str().unwrap_or_default().to_string())
        .collect();
    let question = json!({
        "id": "choice",
        "question": "Allow OpenCode to search the web for up-to-date information?",
        "options": [
            format!("Allow search via {}", names.join(", ")),
            "Choose another provider",
            "Disable web search",
        ],
    });
    let answers = match tokio::time::timeout(
        std::time::Duration::from_secs(60),
        ctx.questions.ask(&ctx.chat_id, vec![question], 60),
    )
    .await
    {
        Ok(Ok(answers)) => answers,
        _ => return ToolOutcome::err("Web search cancelled"),
    };
    match selected(&answers, "choice").as_deref() {
        Some(choice) if choice.starts_with("Allow search via") => {}
        Some("Disable web search") => {
            let _ = stark_store::websearch::select(
                &ctx.store,
                &stark_store::websearch::Selection::Disabled,
            )
            .await;
            return ToolOutcome::err_class(ToolErrorClass::Blocked, "Web search is disabled");
        }
        Some("Choose another provider") => {
            let options: Vec<Value> = providers
                .iter()
                .map(|provider| {
                    json!({
                        "value": provider["id"],
                        "label": provider["name"],
                    })
                })
                .collect();
            let _ = options;
            // Broker questions are option-text based; present names
            // and map back by name, with "random" when none matches.
            let provider_question = json!({
                "id": "provider",
                "question": "Choose a provider for web search.",
                "options": names,
            });
            let answers = match tokio::time::timeout(
                std::time::Duration::from_secs(60),
                ctx.questions.ask(&ctx.chat_id, vec![provider_question], 60),
            )
            .await
            {
                Ok(Ok(answers)) => answers,
                _ => return ToolOutcome::err("Web search cancelled"),
            };
            let picked_name = selected(&answers, "provider");
            let picked = providers
                .iter()
                .find(|provider| picked_name.as_deref() == provider["name"].as_str());
            match picked {
                Some(provider) => {
                    let id = provider["id"].as_str().unwrap_or("").to_string();
                    let _ = stark_store::websearch::select(
                        &ctx.store,
                        &stark_store::websearch::Selection::Provider(id.clone()),
                    )
                    .await;
                    return match stark_store::websearch::query(
                        &ctx.store,
                        query,
                        Some(&id),
                        Some(&ctx.chat_id),
                    )
                    .await
                    {
                        Ok((provider_id, results)) => finish(query, provider_id, &results),
                        Err(error) => search_failure(query, &error),
                    };
                }
                None => {
                    let _ = stark_store::websearch::select(
                        &ctx.store,
                        &stark_store::websearch::Selection::Random,
                    )
                    .await;
                }
            }
        }
        _ => return ToolOutcome::err("Web search cancelled"),
    }
    let _ = first;
    match stark_store::websearch::query(&ctx.store, query, None, Some(&ctx.chat_id)).await {
        Ok((provider_id, results)) => finish(query, provider_id, &results),
        Err(error) => search_failure(query, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_results_matches_upstream_mapping() {
        let results = vec![
            stark_store::websearch::SearchResult {
                url: "https://x.example/a".into(),
                title: Some("A".into()),
                content: Some("body".into()),
                published: Some(1_700_000_000_000),
            },
            stark_store::websearch::SearchResult {
                url: "https://x.example/b".into(),
                title: None,
                content: None,
                published: None,
            },
        ];
        let text = format_results(&results);
        assert!(text.contains("## [A](https://x.example/a)"));
        assert!(text.contains("Published: 2023-11-14T22:13:20.000Z"));
        assert!(text.contains("## [https://x.example/b](https://x.example/b)"));
        assert_eq!(format_results(&[]), NO_RESULTS);
        assert!(websearch_description().contains("current year"));
    }
}
