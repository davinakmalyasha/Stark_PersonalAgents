//! Upstream `SubagentCompletion` outstanding-work formatting.
//!
//! Ports `vendor/opencode/packages/core/src/session/subagent-completion.ts`
//! and the background-job portion of `session/background.ts` over Stark's
//! durable job registry, chat tree and agent store.

use std::collections::{HashMap, HashSet};

use stark_store::ChatStore;
use stark_tools::job_registry::{JobFilter, JobKind, JobRegistry, JobStatus};

/// One running background item owned by a child session or a descendant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutstandingItem {
    Shell {
        session_id: String,
        shell_id: String,
        command: String,
    },
    Image {
        session_id: String,
        path: String,
        model: String,
    },
    Video {
        session_id: String,
        path: String,
    },
    Codemode {
        session_id: String,
        job_id: String,
    },
    Subagent {
        session_id: String,
        child_session_id: String,
        agent: String,
        description: String,
    },
}

fn clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl OutstandingItem {
    pub fn format_line(&self, owner: &str) -> String {
        let location = |session_id: &str| {
            if session_id != owner {
                format!(", in {session_id}")
            } else {
                String::new()
            }
        };
        match self {
            Self::Shell {
                session_id,
                shell_id,
                command,
            } => format!(
                "- shell ({}{location}): {}",
                shell_id,
                clean(command),
                location = location(session_id)
            ),
            Self::Image {
                session_id,
                path,
                model,
            } => format!(
                "- image ({model}{location}): {path}",
                location = location(session_id)
            ),
            Self::Video { session_id, path } => {
                format!(
                    "- video ({path}{location})",
                    location = location(session_id)
                )
            }
            Self::Codemode { session_id, job_id } => {
                format!(
                    "- Code Mode script ({job_id}{location})",
                    location = location(session_id)
                )
            }
            Self::Subagent {
                session_id,
                child_session_id,
                agent,
                description,
            } => format!(
                "- subagent ({agent}, sessionID: {child_session_id}{location}): {}",
                clean(description),
                location = location(session_id)
            ),
        }
    }
}

/// Rendered `<background-result>` notice for one subagent report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentNotice {
    pub text: String,
    /// State attribute in the model-visible notice; completed children with
    /// outstanding work say `running` while metadata keeps the actual status.
    pub model_state: String,
}

/// Upstream `SubagentCompletion.deliver`: render the synthetic notice and
/// suppress still-running lists when `subagent_join` is enabled.
pub fn render_subagent_notice(
    state: &str,
    body: &str,
    child_session_id: &str,
    description: &str,
    outstanding: &[OutstandingItem],
    join: bool,
) -> SubagentNotice {
    let background: &[OutstandingItem] = if join { &[] } else { outstanding };
    let model_state = if state == "completed" && !background.is_empty() {
        "running"
    } else {
        state
    };
    let formatted = format_subagent_body(body, child_session_id, background);
    SubagentNotice {
        text: format!(
            "<background-result kind=\"subagent\" sessionID=\"{child_session_id}\" state=\"{model_state}\" description=\"{description}\">\n{formatted}\n</background-result>"
        ),
        model_state: model_state.to_string(),
    }
}

/// Upstream `SubagentCompletion.formatBody`: append the running-background
/// list only when the snapshot is non-empty.
pub fn format_subagent_body(
    body: &str,
    child_session_id: &str,
    background: &[OutstandingItem],
) -> String {
    if background.is_empty() {
        return body.to_string();
    }
    let lines: Vec<String> = background
        .iter()
        .map(|item| item.format_line(child_session_id))
        .collect();
    format!(
        "{body}\n\nBackground work still running:\n{}",
        lines.join("\n")
    )
}

fn descends(parents: &HashMap<String, String>, session_id: &str, ancestor: &str) -> bool {
    let mut seen = HashSet::new();
    let mut current = session_id.to_string();
    loop {
        if current == ancestor {
            return true;
        }
        if !seen.insert(current.clone()) {
            return false;
        }
        let Some(parent) = parents.get(&current) else {
            return false;
        };
        current = parent.clone();
    }
}

/// Upstream `SessionBackground.outstanding`: running background jobs owned
/// by `root_chat` or its descendants, plus active descendant sessions not
/// already represented by a running subagent job. Persistent shells are
/// included in the snapshot (report holding filters them separately).
pub async fn session_outstanding(store: &ChatStore, root_chat: &str) -> Vec<OutstandingItem> {
    let chats = store.all_chats().await;
    let mut parents: HashMap<String, String> = HashMap::new();
    for row in &chats {
        let id = row.get("id").and_then(|value| value.as_str()).unwrap_or("");
        let parent = row
            .get("parentChatId")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if !id.is_empty() && !parent.is_empty() {
            parents.insert(id.to_string(), parent.to_string());
        }
    }
    let registry = JobRegistry::for_root(store.harness_root().to_path_buf());
    let parent_of = |id: &str| parents.get(id).cloned();
    let jobs = registry.list(
        &JobFilter {
            session_id: Some(root_chat.to_string()),
            status: Some(JobStatus::Running),
            descendants: true,
            ..JobFilter::default()
        },
        &parent_of,
    );
    let mut items = Vec::new();
    let mut represented_children: HashSet<String> = HashSet::new();
    for job in jobs {
        match job.kind {
            JobKind::Shell => items.push(OutstandingItem::Shell {
                session_id: job.session_id,
                shell_id: job.shell_id.unwrap_or_else(|| job.id.clone()),
                command: job.command.or(job.title).unwrap_or_default(),
            }),
            JobKind::Image => items.push(OutstandingItem::Image {
                session_id: job.session_id,
                path: job.path.unwrap_or_default(),
                model: job.model.unwrap_or_default(),
            }),
            JobKind::Video => items.push(OutstandingItem::Video {
                session_id: job.session_id,
                path: job.path.unwrap_or_default(),
            }),
            JobKind::Codemode => items.push(OutstandingItem::Codemode {
                session_id: job.session_id,
                job_id: job.id,
            }),
            JobKind::Subagent => {
                let child = job
                    .child_session_id
                    .clone()
                    .unwrap_or_else(|| job.id.clone());
                represented_children.insert(child.clone());
                items.push(OutstandingItem::Subagent {
                    session_id: job.session_id,
                    child_session_id: child,
                    agent: job.agent.unwrap_or_else(|| "subagent".to_string()),
                    description: job
                        .description
                        .or(job.title)
                        .unwrap_or_else(|| "Subagent".to_string()),
                });
            }
        }
    }
    if let Ok(agents) = stark_store::AgentStore::open(store.harness_root()).await
        && let Ok(records) = agents.list(None).await
    {
        let mut active: Vec<_> = records
            .into_iter()
            .filter(|agent| {
                agent.chat_id != root_chat
                    && agent.status == "running"
                    && !represented_children.contains(&agent.chat_id)
                    && descends(&parents, &agent.chat_id, root_chat)
            })
            .collect();
        active.sort_by(|left, right| left.chat_id.cmp(&right.chat_id));
        for agent in active {
            if !represented_children.insert(agent.chat_id.clone()) {
                continue;
            }
            let parent = parents
                .get(&agent.chat_id)
                .cloned()
                .unwrap_or_else(|| root_chat.to_string());
            let title = chats
                .iter()
                .find(|row| {
                    row.get("id").and_then(|value| value.as_str()) == Some(agent.chat_id.as_str())
                })
                .and_then(|row| row.get("title"))
                .and_then(|value| value.as_str())
                .filter(|title| !title.trim().is_empty())
                .map(str::to_string)
                .or_else(|| (!agent.nickname.trim().is_empty()).then(|| agent.nickname.clone()))
                .unwrap_or_else(|| "Subagent".to_string());
            let agent_name = if agent.scope.trim().is_empty() {
                "subagent".to_string()
            } else {
                agent.scope.clone()
            };
            items.push(OutstandingItem::Subagent {
                session_id: parent,
                child_session_id: agent.chat_id,
                agent: agent_name,
                description: title,
            });
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_matches_upstream_subagent_completion_fixture() {
        let child = "ses_child";
        let grandchild = "ses_grandchild";
        let other = "ses_other";
        assert_eq!(
            format_subagent_body("Report body", child, &[]),
            "Report body"
        );
        let items = vec![
            OutstandingItem::Shell {
                session_id: child.to_string(),
                shell_id: "shell_1".to_string(),
                command: "bun test\n  --watch".to_string(),
            },
            OutstandingItem::Shell {
                session_id: grandchild.to_string(),
                shell_id: "shell_2".to_string(),
                command: "  echo   hi  ".to_string(),
            },
            OutstandingItem::Image {
                session_id: child.to_string(),
                path: "/tmp/chart.png".to_string(),
                model: "openai/gpt-image-1".to_string(),
            },
            OutstandingItem::Image {
                session_id: other.to_string(),
                path: "/tmp/other.png".to_string(),
                model: "acme/image".to_string(),
            },
            OutstandingItem::Subagent {
                session_id: child.to_string(),
                child_session_id: grandchild.to_string(),
                agent: "explore".to_string(),
                description: "Audit\n routes".to_string(),
            },
        ];
        assert_eq!(
            format_subagent_body("Report body", child, &items),
            [
                "Report body",
                "",
                "Background work still running:",
                "- shell (shell_1): bun test --watch",
                "- shell (shell_2, in ses_grandchild): echo hi",
                "- image (openai/gpt-image-1): /tmp/chart.png",
                "- image (acme/image, in ses_other): /tmp/other.png",
                "- subagent (explore, sessionID: ses_grandchild): Audit routes",
            ]
            .join("\n")
        );
    }

    #[test]
    fn notice_renders_running_state_only_when_outstanding_is_visible() {
        let child = "ses_deliver_child";
        let outstanding = vec![OutstandingItem::Shell {
            session_id: child.to_string(),
            shell_id: "shell_1".to_string(),
            command: "bun test".to_string(),
        }];
        let notice = render_subagent_notice(
            "completed",
            "All green",
            child,
            "Deliver report",
            &outstanding,
            false,
        );
        assert_eq!(notice.model_state, "running");
        assert_eq!(
            notice.text,
            [
                "<background-result kind=\"subagent\" sessionID=\"ses_deliver_child\" state=\"running\" description=\"Deliver report\">",
                "All green",
                "",
                "Background work still running:",
                "- shell (shell_1): bun test",
                "</background-result>",
            ]
            .join("\n")
        );
        let joined = render_subagent_notice(
            "completed",
            "All green",
            child,
            "Deliver report",
            &outstanding,
            true,
        );
        assert_eq!(joined.model_state, "completed");
        assert_eq!(
            joined.text,
            "<background-result kind=\"subagent\" sessionID=\"ses_deliver_child\" state=\"completed\" description=\"Deliver report\">\nAll green\n</background-result>"
        );
        let cancelled = render_subagent_notice(
            "cancelled",
            "Subagent cancelled",
            child,
            "Deliver report",
            &outstanding,
            false,
        );
        assert_eq!(cancelled.model_state, "cancelled");
        assert!(cancelled.text.contains("Background work still running:"));
        assert!(cancelled.text.contains("state=\"cancelled\""));
    }

    #[tokio::test]
    async fn outstanding_collects_running_descendant_jobs_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let parent = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "Parent",
                "mock",
            )
            .await
            .unwrap();
        let parent_id = parent["id"].as_str().unwrap().to_string();
        let child = store
            .create_child_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "Child",
                "mock",
                &parent_id,
            )
            .await
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        let grandchild = store
            .create_child_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "Grandchild",
                "mock",
                &child_id,
            )
            .await
            .unwrap();
        let grandchild_id = grandchild["id"].as_str().unwrap().to_string();
        let registry = JobRegistry::for_root(dir.path());
        let mut shell =
            stark_tools::job_registry::JobInfo::new("shell-row", JobKind::Shell, child_id.clone());
        shell.shell_id = Some("sh_1".to_string());
        shell.command = Some("bun test\n --watch".to_string());
        registry.register(shell);
        let mut nested = stark_tools::job_registry::JobInfo::new(
            "nested-job",
            JobKind::Subagent,
            child_id.clone(),
        );
        nested.child_session_id = Some(grandchild_id.clone());
        nested.agent = Some("explore".to_string());
        nested.description = Some("nested\naudit".to_string());
        registry.register(nested);
        let mut other =
            stark_tools::job_registry::JobInfo::new("other-job", JobKind::Shell, parent_id.clone());
        other.shell_id = Some("sh_other".to_string());
        other.command = Some("unrelated".to_string());
        registry.register(other);
        let mut finished = stark_tools::job_registry::JobInfo::new(
            "finished",
            JobKind::Codemode,
            child_id.clone(),
        );
        finished.status = JobStatus::Completed;
        registry.register(finished);

        let items = session_outstanding(&store, &child_id).await;
        assert_eq!(
            items,
            vec![
                OutstandingItem::Shell {
                    session_id: child_id.clone(),
                    shell_id: "sh_1".to_string(),
                    command: "bun test\n --watch".to_string(),
                },
                OutstandingItem::Subagent {
                    session_id: child_id.clone(),
                    child_session_id: grandchild_id,
                    agent: "explore".to_string(),
                    description: "nested\naudit".to_string(),
                },
            ]
        );
    }
}
