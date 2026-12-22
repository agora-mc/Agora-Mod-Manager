//! Authenticated item voting on a registry item's GitHub vote issue.
//!
//! A vote is the signed-in user's own thumbs-up or thumbs-down reaction on the
//! issue the registry maps to the item. Nothing else is changed. Shared by the
//! desktop app and the CLI; requests go through the checked HTTP helpers, so
//! the network gate and URL policy apply.

use crate::ctx::Ctx;
use crate::error::{LauncherError, LauncherResult};
use crate::governance::{github_headers, GovernanceService};
use crate::registry::RegistryService;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemVote {
    Upvote,
    Downvote,
}

impl ItemVote {
    fn graphql_content(self) -> &'static str {
        match self {
            Self::Upvote => "THUMBS_UP",
            Self::Downvote => "THUMBS_DOWN",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ItemVoteState {
    pub vote: Option<ItemVote>,
    pub conflicted: bool,
}

#[derive(Debug, Clone)]
struct VoteTarget {
    owner: String,
    repository: String,
    issue_number: i32,
}

#[derive(Debug, serde::Deserialize)]
struct GraphQlEnvelope<T> {
    data: Option<T>,
    errors: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, serde::Deserialize)]
struct VoteQueryData {
    repository: Option<VoteQueryRepository>,
}

#[derive(Debug, serde::Deserialize)]
struct VoteQueryRepository {
    issue: Option<VoteQueryIssue>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct VoteQueryIssue {
    id: String,
    reaction_groups: Vec<VoteReactionGroup>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct VoteReactionGroup {
    content: String,
    viewer_has_reacted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoteMutation {
    Add(ItemVote),
    Remove(ItemVote),
}

#[derive(Debug)]
struct VoteSnapshot {
    issue_node_id: String,
    upvote: bool,
    downvote: bool,
}

static VOTE_MUTATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn resolve_vote_target(ctx: Ctx, item_id: &str) -> LauncherResult<VoteTarget> {
    let registry = RegistryService::new(ctx);
    // Minecraft's items and another game's entries vote under the same rules;
    // only the table they are read from differs, because Minecraft's Browse
    // queries never see the other one (MASTER_SPEC §26.8).
    let is_immune = match registry.get_item_by_id(item_id)? {
        Some(item) => item.is_immune,
        None => match registry.get_game_item(item_id)? {
            Some(entry) => entry.is_immune,
            None => {
                return Err(LauncherError::Generic {
                    code: "ERR_GOVERNANCE_ITEM_NOT_FOUND".to_string(),
                    message: "This curated item is no longer available in the registry."
                        .to_string(),
                })
            }
        },
    };
    if is_immune {
        return Err(LauncherError::Generic {
            code: "ERR_GOVERNANCE_VOTE_IMMUNE".to_string(),
            message: "This curator-protected item does not accept votes.".to_string(),
        });
    }

    let governance = GovernanceService::new(registry);
    let summary =
        governance
            .get_governance_summary(item_id)?
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_GOVERNANCE_NO_VOTE_ISSUE".to_string(),
                message: "Voting is not available for this item in the current registry build."
                    .to_string(),
            })?;
    let issue_number = summary
        .vote_issue_number
        .and_then(|number| i32::try_from(number).ok())
        .filter(|number| *number > 0)
        .ok_or_else(|| LauncherError::Generic {
            code: "ERR_GOVERNANCE_NO_VOTE_ISSUE".to_string(),
            message: "This item does not have a voting issue.".to_string(),
        })?;

    let config = governance.config();
    let (owner, repository) =
        config
            .repository
            .split_once('/')
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_GOVERNANCE_CONFIG".to_string(),
                message: "The governance repository configuration is invalid.".to_string(),
            })?;
    if owner.is_empty() || repository.is_empty() || repository.contains('/') {
        return Err(LauncherError::Generic {
            code: "ERR_GOVERNANCE_CONFIG".to_string(),
            message: "The governance repository configuration is invalid.".to_string(),
        });
    }

    Ok(VoteTarget {
        owner: owner.to_string(),
        repository: repository.to_string(),
        issue_number,
    })
}

async fn resolve_vote_target_blocking(ctx: &Ctx, item_id: &str) -> LauncherResult<VoteTarget> {
    let ctx = ctx.clone();
    let item_id = item_id.to_string();
    tokio::task::spawn_blocking(move || resolve_vote_target(ctx, &item_id))
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_GOVERNANCE_QUERY".to_string(),
            message: "Voting target lookup failed.".to_string(),
        })?
}

async fn github_graphql<T: serde::de::DeserializeOwned>(
    ctx: &Ctx,
    body: &serde_json::Value,
    operation: &str,
) -> LauncherResult<T> {
    let mut token = crate::auth::get_valid_access_token()
        .await
        .ok_or(LauncherError::AuthRequired)?;
    let request_body = serde_json::to_vec(body).map_err(|_| LauncherError::Generic {
        code: "ERR_GOVERNANCE_VOTE".to_string(),
        message: "Failed to encode the vote request.".to_string(),
    })?;

    for attempt in 0..2 {
        let _permit = crate::github_ratelimit::acquire_github_permit().await;
        let response = crate::http_client::checked_send(
            &ctx.http_clients,
            crate::http_client::ClientCategory::GitHub,
            reqwest::Method::POST,
            "https://api.github.com/graphql",
            &github_headers(&token, None),
            Some(request_body.clone()),
            Some("application/json"),
        )
        .await
        .map_err(|_| LauncherError::NetworkOffline)?;

        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            if attempt == 0
                && crate::auth::try_refresh_after_401_with_token(&token)
                    .await
                    .is_ok()
            {
                token = crate::auth::get_valid_access_token()
                    .await
                    .ok_or(LauncherError::AuthExpired)?;
                continue;
            }
            let _ = crate::auth::clear_token();
            return Err(LauncherError::AuthExpired);
        }
        if crate::github_ratelimit::is_rate_limit_response(&response) {
            let retry_after = crate::github_ratelimit::parse_retry_after(&response);
            crate::github_ratelimit::report_rate_limit(retry_after).await;
            return Err(LauncherError::Generic {
                code: "ERR_RATE_LIMITED".to_string(),
                message: "GitHub rate limited the vote request. Try again shortly.".to_string(),
            });
        }
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(LauncherError::Generic {
                code: "ERR_GOVERNANCE_VOTE_FORBIDDEN".to_string(),
                message: "GitHub did not grant permission to change issue reactions.".to_string(),
            });
        }
        if !response.status().is_success() {
            return Err(LauncherError::Generic {
                code: "ERR_GOVERNANCE_VOTE".to_string(),
                message: format!("GitHub could not complete the {operation} request."),
            });
        }

        let response_text = crate::http_client::checked_response_text(
            response,
            crate::http_client::ClientCategory::GitHub,
        )
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_GOVERNANCE_VOTE".to_string(),
            message: "GitHub returned an invalid vote response.".to_string(),
        })?;
        let envelope: GraphQlEnvelope<T> =
            serde_json::from_str(&response_text).map_err(|_| LauncherError::Generic {
                code: "ERR_GOVERNANCE_VOTE".to_string(),
                message: "GitHub returned an invalid vote response.".to_string(),
            })?;
        if envelope.errors.is_some_and(|errors| !errors.is_empty()) {
            return Err(LauncherError::Generic {
                code: "ERR_GOVERNANCE_VOTE".to_string(),
                message: format!("GitHub rejected the {operation} request."),
            });
        }
        return envelope.data.ok_or_else(|| LauncherError::Generic {
            code: "ERR_GOVERNANCE_VOTE".to_string(),
            message: "GitHub returned an empty vote response.".to_string(),
        });
    }

    Err(LauncherError::AuthExpired)
}

fn state_from_snapshot(snapshot: &VoteSnapshot) -> ItemVoteState {
    match (snapshot.upvote, snapshot.downvote) {
        (true, false) => ItemVoteState {
            vote: Some(ItemVote::Upvote),
            conflicted: false,
        },
        (false, true) => ItemVoteState {
            vote: Some(ItemVote::Downvote),
            conflicted: false,
        },
        (true, true) => ItemVoteState {
            vote: None,
            conflicted: true,
        },
        (false, false) => ItemVoteState {
            vote: None,
            conflicted: false,
        },
    }
}

fn plan_vote_mutations(snapshot: &VoteSnapshot, desired: Option<ItemVote>) -> Vec<VoteMutation> {
    let mut operations = Vec::new();
    if snapshot.upvote && desired != Some(ItemVote::Upvote) {
        operations.push(VoteMutation::Remove(ItemVote::Upvote));
    }
    if snapshot.downvote && desired != Some(ItemVote::Downvote) {
        operations.push(VoteMutation::Remove(ItemVote::Downvote));
    }
    if desired == Some(ItemVote::Upvote) && !snapshot.upvote {
        operations.push(VoteMutation::Add(ItemVote::Upvote));
    }
    if desired == Some(ItemVote::Downvote) && !snapshot.downvote {
        operations.push(VoteMutation::Add(ItemVote::Downvote));
    }
    operations
}

async fn fetch_vote_snapshot(ctx: &Ctx, target: &VoteTarget) -> LauncherResult<VoteSnapshot> {
    let body = serde_json::json!({
        "query": r#"
            query ItemVote($owner: String!, $repository: String!, $number: Int!) {
              repository(owner: $owner, name: $repository) {
                issue(number: $number) {
                  id
                  reactionGroups {
                    content
                    viewerHasReacted
                  }
                }
              }
            }
        "#,
        "variables": {
            "owner": &target.owner,
            "repository": &target.repository,
            "number": target.issue_number,
        },
    });
    let data: VoteQueryData = github_graphql(ctx, &body, "vote lookup").await?;
    let issue = data
        .repository
        .and_then(|repository| repository.issue)
        .ok_or_else(|| LauncherError::Generic {
            code: "ERR_GOVERNANCE_VOTE_ISSUE_GONE".to_string(),
            message: "The voting issue could not be found.".to_string(),
        })?;

    let mut snapshot = VoteSnapshot {
        issue_node_id: issue.id,
        upvote: false,
        downvote: false,
    };
    for group in issue.reaction_groups {
        if !group.viewer_has_reacted {
            continue;
        }
        match group.content.as_str() {
            "THUMBS_UP" => snapshot.upvote = true,
            "THUMBS_DOWN" => snapshot.downvote = true,
            _ => {}
        }
    }
    Ok(snapshot)
}

async fn apply_vote_mutation(
    ctx: &Ctx,
    issue_node_id: &str,
    operation: VoteMutation,
) -> LauncherResult<()> {
    let (query, vote) = match operation {
        VoteMutation::Add(vote) => (
            r#"mutation ItemVote($subjectId: ID!, $content: ReactionContent!) {
                 addReaction(input: { subjectId: $subjectId, content: $content }) {
                   reaction { content }
                 }
               }"#,
            vote,
        ),
        VoteMutation::Remove(vote) => (
            r#"mutation ItemVote($subjectId: ID!, $content: ReactionContent!) {
                 removeReaction(input: { subjectId: $subjectId, content: $content }) {
                   reaction { content }
                 }
               }"#,
            vote,
        ),
    };
    let body = serde_json::json!({
        "query": query,
        "variables": {
            "subjectId": issue_node_id,
            "content": vote.graphql_content(),
        },
    });
    let _: serde_json::Value = github_graphql(ctx, &body, "vote update").await?;
    Ok(())
}

/// Return the authenticated user's direct vote on an item's vote issue.
pub async fn get_item_vote(ctx: &Ctx, item_id: &str) -> LauncherResult<ItemVoteState> {
    let target = resolve_vote_target_blocking(ctx, item_id).await?;
    let snapshot = fetch_vote_snapshot(ctx, &target).await?;
    Ok(state_from_snapshot(&snapshot))
}

/// Make the authenticated user's direct reaction match the requested vote.
/// `None` retracts any vote. A partial change is rolled back.
pub async fn set_item_vote(
    ctx: &Ctx,
    item_id: &str,
    vote: Option<ItemVote>,
) -> LauncherResult<ItemVoteState> {
    let target = resolve_vote_target_blocking(ctx, item_id).await?;
    let _vote_guard = VOTE_MUTATION_LOCK.lock().await;
    let snapshot = fetch_vote_snapshot(ctx, &target).await?;
    let mut applied = Vec::new();
    for operation in plan_vote_mutations(&snapshot, vote) {
        if let Err(error) = apply_vote_mutation(ctx, &snapshot.issue_node_id, operation).await {
            for completed in applied.into_iter().rev() {
                let inverse = match completed {
                    VoteMutation::Add(direction) => VoteMutation::Remove(direction),
                    VoteMutation::Remove(direction) => VoteMutation::Add(direction),
                };
                let _ = apply_vote_mutation(ctx, &snapshot.issue_node_id, inverse).await;
            }
            return Err(error);
        }
        applied.push(operation);
    }
    let updated = fetch_vote_snapshot(ctx, &target).await?;
    Ok(state_from_snapshot(&updated))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minecraft's items and another game's entries both vote; this is the
    /// smallest catalog that carries both, plus the summary rows that name
    /// their vote issues.
    const VOTING_CATALOG: &str = r#"
        CREATE TABLE registry_items (
            id TEXT PRIMARY KEY, name TEXT, content_type TEXT,
            download_strategy TEXT, source_identifier TEXT, sha256 TEXT,
            upvotes INTEGER, downvotes INTEGER, net_score INTEGER,
            velocity REAL, status TEXT, is_immune INTEGER,
            immunity_reason TEXT, allow_comments INTEGER, icon_url TEXT,
            gallery_urls_json TEXT, date_added TEXT, compatible_versions_json TEXT,
            description TEXT, body_markdown TEXT, page_url TEXT, license_id TEXT,
            source_updated_at TEXT, modrinth_id TEXT, download_sources_json TEXT
        );
        CREATE TABLE game_catalog_items (
            id TEXT PRIMARY KEY, game TEXT NOT NULL, name TEXT NOT NULL,
            author TEXT, content_type TEXT NOT NULL, download_strategy TEXT NOT NULL,
            source_identifier TEXT NOT NULL, sha256 TEXT,
            download_sources_json TEXT NOT NULL DEFAULT '[]',
            game_compatibility_json TEXT NOT NULL, provides_framework TEXT,
            description TEXT, license_id TEXT, page_url TEXT, icon_url TEXT,
            status TEXT NOT NULL DEFAULT 'active', date_added TEXT,
            upvotes INTEGER NOT NULL DEFAULT 0, downvotes INTEGER NOT NULL DEFAULT 0,
            net_score INTEGER NOT NULL DEFAULT 0, is_immune INTEGER NOT NULL DEFAULT 0,
            curator_note TEXT, categories_json TEXT NOT NULL DEFAULT '[]'
        );
        CREATE TABLE governance_summary (
            item_id TEXT PRIMARY KEY, vote_issue_number INTEGER, vote_issue_url TEXT,
            raw_upvotes INTEGER NOT NULL DEFAULT 0, raw_downvotes INTEGER NOT NULL DEFAULT 0,
            counted_upvotes INTEGER NOT NULL DEFAULT 0,
            counted_downvotes INTEGER NOT NULL DEFAULT 0,
            quarantined_upvotes INTEGER NOT NULL DEFAULT 0,
            quarantined_downvotes INTEGER NOT NULL DEFAULT 0,
            conflicted_users INTEGER NOT NULL DEFAULT 0, status_reason TEXT,
            compiled_at TEXT NOT NULL
        );
        INSERT INTO registry_items (id, name, content_type, download_strategy,
            source_identifier, upvotes, downvotes, net_score, velocity, status,
            is_immune, allow_comments, compatible_versions_json, download_sources_json)
        VALUES ('sodium', 'Sodium', 'mod', 'github_release', 'owner/repo',
            0, 0, 0, 0.0, 'active', 0, 1, '[]', '[]'),
            ('protected-mod', 'Protected Mod', 'mod', 'github_release', 'owner/repo',
            0, 0, 0, 0.0, 'active', 1, 1, '[]', '[]');
        INSERT INTO game_catalog_items (id, game, name, content_type, download_strategy,
            source_identifier, game_compatibility_json, is_immune)
        VALUES ('skyui', 'skyrim-se', 'SkyUI', 'mod', 'manual_link',
            'https://example.invalid/skyui', '[]', 0),
            ('quiet-skyrim', 'skyrim-se', 'Quiet', 'mod', 'manual_link',
            'https://example.invalid/quiet', '[]', 0),
            ('protected-skyrim', 'skyrim-se', 'Protected', 'mod', 'manual_link',
            'https://example.invalid/protected', '[]', 1);
        INSERT INTO governance_summary (item_id, vote_issue_number, compiled_at)
        VALUES ('sodium', 4, '2026-01-01T00:00:00+00:00'),
            ('protected-mod', 5, '2026-01-01T00:00:00+00:00'),
            ('skyui', 47, '2026-01-01T00:00:00+00:00'),
            ('quiet-skyrim', NULL, '2026-01-01T00:00:00+00:00'),
            ('protected-skyrim', 48, '2026-01-01T00:00:00+00:00');
    "#;

    fn catalog_ctx() -> (tempfile::TempDir, Ctx) {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("registry.db")).unwrap();
        conn.execute_batch(VOTING_CATALOG).unwrap();
        drop(conn);
        let ctx = Ctx::for_testing(dir.path().to_owned());
        (dir, ctx)
    }

    /// A catalog compiled before votes were written for other games: an entry
    /// presents no vote issue there (the summary table's foreign key kept game
    /// entries out of it), and voting must say that rather than fail the read.
    const OLD_VOTING_CATALOG: &str = r#"
        CREATE TABLE registry_items (
            id TEXT PRIMARY KEY, name TEXT, content_type TEXT,
            download_strategy TEXT, source_identifier TEXT, sha256 TEXT,
            upvotes INTEGER, downvotes INTEGER, net_score INTEGER,
            velocity REAL, status TEXT, is_immune INTEGER,
            immunity_reason TEXT, allow_comments INTEGER, icon_url TEXT,
            gallery_urls_json TEXT, date_added TEXT, compatible_versions_json TEXT,
            description TEXT, body_markdown TEXT, page_url TEXT, license_id TEXT,
            source_updated_at TEXT, modrinth_id TEXT, download_sources_json TEXT
        );
        CREATE TABLE game_catalog_items (
            id TEXT PRIMARY KEY, game TEXT NOT NULL, name TEXT NOT NULL,
            author TEXT, content_type TEXT NOT NULL, download_strategy TEXT NOT NULL,
            source_identifier TEXT NOT NULL, sha256 TEXT NOT NULL,
            download_sources_json TEXT NOT NULL DEFAULT '[]',
            game_compatibility_json TEXT NOT NULL, description TEXT,
            license_id TEXT, page_url TEXT, icon_url TEXT,
            status TEXT NOT NULL DEFAULT 'active', date_added TEXT
        );
        CREATE TABLE governance_summary (
            item_id TEXT PRIMARY KEY, vote_issue_number INTEGER, vote_issue_url TEXT,
            raw_upvotes INTEGER NOT NULL DEFAULT 0, raw_downvotes INTEGER NOT NULL DEFAULT 0,
            counted_upvotes INTEGER NOT NULL DEFAULT 0,
            counted_downvotes INTEGER NOT NULL DEFAULT 0,
            quarantined_upvotes INTEGER NOT NULL DEFAULT 0,
            quarantined_downvotes INTEGER NOT NULL DEFAULT 0,
            conflicted_users INTEGER NOT NULL DEFAULT 0, status_reason TEXT,
            compiled_at TEXT NOT NULL,
            FOREIGN KEY (item_id) REFERENCES registry_items(id)
        );
        INSERT INTO registry_items (id, name, content_type, download_strategy,
            source_identifier, upvotes, downvotes, net_score, velocity, status,
            is_immune, allow_comments, compatible_versions_json, download_sources_json)
        VALUES ('sodium', 'Sodium', 'mod', 'github_release', 'owner/repo',
            0, 0, 0, 0.0, 'active', 0, 1, '[]', '[]');
        INSERT INTO game_catalog_items (id, game, name, content_type, download_strategy,
            source_identifier, sha256, game_compatibility_json)
        VALUES ('skyui', 'skyrim-se', 'SkyUI', 'mod', 'manual_link',
            'https://example.invalid/skyui', 'b', '[]');
        INSERT INTO governance_summary (item_id, vote_issue_number, compiled_at)
        VALUES ('sodium', 4, '2026-01-01T00:00:00+00:00');
    "#;

    fn old_catalog_ctx() -> (tempfile::TempDir, Ctx) {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("registry.db")).unwrap();
        conn.execute_batch(OLD_VOTING_CATALOG).unwrap();
        drop(conn);
        let ctx = Ctx::for_testing(dir.path().to_owned());
        (dir, ctx)
    }

    fn error_code(result: LauncherResult<VoteTarget>) -> String {
        match result {
            Err(LauncherError::Generic { code, .. }) => code,
            Err(other) => panic!("expected a named error, got {other:?}"),
            Ok(target) => panic!("expected a refusal, got {target:?}"),
        }
    }

    #[test]
    fn an_other_games_entry_with_a_vote_issue_resolves_like_minecrafts() {
        let (_dir, ctx) = catalog_ctx();
        let game = resolve_vote_target(ctx.clone(), "skyui").expect("the reply's entry votes");
        assert_eq!(game.issue_number, 47);
        assert!(!game.owner.is_empty() && !game.repository.is_empty());

        let minecraft = resolve_vote_target(ctx, "sodium").expect("Minecraft still votes");
        assert_eq!(minecraft.issue_number, 4);
    }

    #[test]
    fn a_curator_protected_entry_of_another_game_refuses_votes() {
        let (_dir, ctx) = catalog_ctx();
        assert_eq!(
            error_code(resolve_vote_target(ctx.clone(), "protected-skyrim")),
            "ERR_GOVERNANCE_VOTE_IMMUNE"
        );
        assert_eq!(
            error_code(resolve_vote_target(ctx, "protected-mod")),
            "ERR_GOVERNANCE_VOTE_IMMUNE"
        );
    }

    #[test]
    fn an_other_games_entry_without_a_vote_issue_says_so() {
        let (_dir, ctx) = catalog_ctx();
        assert_eq!(
            error_code(resolve_vote_target(ctx, "quiet-skyrim")),
            "ERR_GOVERNANCE_NO_VOTE_ISSUE"
        );
    }

    #[test]
    fn an_unknown_id_is_still_not_found() {
        let (_dir, ctx) = catalog_ctx();
        assert_eq!(
            error_code(resolve_vote_target(ctx, "no-such-entry")),
            "ERR_GOVERNANCE_ITEM_NOT_FOUND"
        );
    }

    /// A catalog compiled before votes were written for other games still
    /// answers a vote lookup: an entry there has no issue, which is the answer,
    /// not a failed read. Minecraft's own item is unchanged.
    #[test]
    fn an_old_catalog_says_no_vote_issue_rather_than_failing_the_read() {
        let (_dir, ctx) = old_catalog_ctx();
        assert_eq!(
            error_code(resolve_vote_target(ctx.clone(), "skyui")),
            "ERR_GOVERNANCE_NO_VOTE_ISSUE"
        );
        let minecraft = resolve_vote_target(ctx, "sodium").expect("Minecraft still votes");
        assert_eq!(minecraft.issue_number, 4);
    }

    fn snapshot(upvote: bool, downvote: bool) -> VoteSnapshot {
        VoteSnapshot {
            issue_node_id: "issue-node".to_string(),
            upvote,
            downvote,
        }
    }

    #[test]
    fn conflicted_reactions_are_reported_without_a_selected_vote() {
        assert_eq!(
            state_from_snapshot(&snapshot(true, true)),
            ItemVoteState {
                vote: None,
                conflicted: true,
            }
        );
    }

    #[test]
    fn a_single_reaction_is_reported_as_that_vote() {
        assert_eq!(
            state_from_snapshot(&snapshot(false, true)).vote,
            Some(ItemVote::Downvote)
        );
        assert_eq!(state_from_snapshot(&snapshot(false, false)).vote, None);
    }

    #[test]
    fn switching_vote_removes_the_old_reaction_before_adding_the_new_one() {
        assert_eq!(
            plan_vote_mutations(&snapshot(true, false), Some(ItemVote::Downvote)),
            vec![
                VoteMutation::Remove(ItemVote::Upvote),
                VoteMutation::Add(ItemVote::Downvote),
            ]
        );
    }

    #[test]
    fn selecting_a_direction_repairs_conflicted_reactions() {
        assert_eq!(
            plan_vote_mutations(&snapshot(true, true), Some(ItemVote::Upvote)),
            vec![VoteMutation::Remove(ItemVote::Downvote)]
        );
    }

    #[test]
    fn clearing_vote_removes_every_existing_direction() {
        assert_eq!(
            plan_vote_mutations(&snapshot(true, true), None),
            vec![
                VoteMutation::Remove(ItemVote::Upvote),
                VoteMutation::Remove(ItemVote::Downvote),
            ]
        );
    }

    #[test]
    fn repeating_the_current_vote_changes_nothing() {
        assert!(plan_vote_mutations(&snapshot(true, false), Some(ItemVote::Upvote)).is_empty());
    }

    #[test]
    fn votes_serialize_in_the_desktop_wire_format() {
        assert_eq!(
            serde_json::to_value(ItemVote::Upvote).unwrap(),
            serde_json::json!("upvote")
        );
    }
}
