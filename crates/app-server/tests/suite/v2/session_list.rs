use std::cmp::Reverse;
use std::fs;
use std::fs::{FileTimes, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::Result;
use app_test_support::{
    McpProcess, create_fake_rollout, create_fake_rollout_with_source, rollout_path, to_response,
};
use arkret_canonical::Timestamp;
use pretty_assertions::assert_eq;
use savfox_app_server_protocol::{
    GitInfo as ApiGitInfo, JSONRPCError, JSONRPCResponse, RequestId, SessionListResponse,
    SessionSortKey, SessionSource, SessionSourceKind,
};
use savfox_core::ARCHIVED_SESSIONS_SUBDIR;
use savfox_protocol::SessionId;
use savfox_protocol::protocol::{
    GitInfo as CoreGitInfo, SessionSource as CoreSessionSource, SubAgentSource,
};
use tempfile::TempDir;
use tokio::time::timeout;
use uuid::Uuid;

const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn init_mcp(savfox_home: &Path) -> Result<McpProcess> {
    let mut mcp = McpProcess::new(savfox_home).await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;
    Ok(mcp)
}

async fn list_sessions(
    mcp: &mut McpProcess,
    cursor: Option<String>,
    limit: Option<u32>,
    providers: Option<Vec<String>>,
    source_kinds: Option<Vec<SessionSourceKind>>,
    archived: Option<bool>,
) -> Result<SessionListResponse> {
    list_sessions_with_sort(mcp, cursor, limit, providers, source_kinds, None, archived).await
}

async fn list_sessions_with_sort(
    mcp: &mut McpProcess,
    cursor: Option<String>,
    limit: Option<u32>,
    providers: Option<Vec<String>>,
    source_kinds: Option<Vec<SessionSourceKind>>,
    sort_key: Option<SessionSortKey>,
    archived: Option<bool>,
) -> Result<SessionListResponse> {
    let request_id = mcp
        .send_session_list_request(savfox_app_server_protocol::SessionListParams {
            cursor,
            limit,
            sort_key,
            model_providers: providers,
            source_kinds,
            archived,
        })
        .await?;
    let resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(request_id)),
    )
    .await??;
    to_response::<SessionListResponse>(resp)
}

fn create_fake_rollouts<F, G>(
    savfox_home: &Path,
    count: usize,
    provider_for_index: F,
    timestamp_for_index: G,
    preview: &str,
) -> Result<Vec<String>>
where
    F: Fn(usize) -> &'static str,
    G: Fn(usize) -> (String, String),
{
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let (ts_file, ts_rfc) = timestamp_for_index(i);
        ids.push(create_fake_rollout(
            savfox_home,
            &ts_file,
            &ts_rfc,
            preview,
            Some(provider_for_index(i)),
            None,
        )?);
    }
    Ok(ids)
}

fn timestamp_at(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> (String, String) {
    (
        format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}"),
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"),
    )
}

fn set_rollout_mtime(path: &Path, updated_at_rfc3339: &str) -> Result<()> {
    let parsed = updated_at_rfc3339.parse::<arkret_canonical::Timestamp>()?;
    let times = FileTimes::new().set_modified(parsed.to_jiff()?.try_into()?);
    OpenOptions::new()
        .append(true)
        .open(path)?
        .set_times(times)?;
    Ok(())
}

#[tokio::test]
async fn session_list_basic_empty() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert!(data.is_empty());
    assert_eq!(next_cursor, None);

    Ok(())
}

// Minimal config.toml for listing.
fn create_minimal_config(savfox_home: &std::path::Path) -> std::io::Result<()> {
    let config_toml = savfox_home.join("config.toml");
    std::fs::write(
        config_toml,
        r#"
approval_policy = "never"

[model]
slug = "mock-model"
provider = "mock_provider"
"#,
    )
}

#[tokio::test]
async fn session_list_pagination_next_cursor_none_on_last_page() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    // Create three rollouts so we can paginate with limit=2.
    let _a = create_fake_rollout(
        savfox_home.path(),
        "2025-01-02T12-00-00",
        "2025-01-02T12:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let _b = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T13-00-00",
        "2025-01-01T13:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let _c = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T12-00-00",
        "2025-01-01T12:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    // Page 1: limit 2 → expect next_cursor Some.
    let SessionListResponse {
        data: data1,
        next_cursor: cursor1,
    } = list_sessions(
        &mut mcp,
        None,
        Some(2),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert_eq!(data1.len(), 2);
    for session in &data1 {
        assert_eq!(session.preview, "Hello");
        assert_eq!(session.model_provider, "mock_provider");
        assert!(session.created_at > 0);
        assert_eq!(session.updated_at, session.created_at);
        assert_eq!(session.cwd, PathBuf::from("/"));
        assert_eq!(session.cli_version, "0.0.0");
        assert_eq!(session.source, SessionSource::Cli);
        assert_eq!(session.git_info, None);
    }
    let cursor1 = cursor1.expect("expected nextCursor on first page");

    // Page 2: with cursor → expect next_cursor None when no more results.
    let SessionListResponse {
        data: data2,
        next_cursor: cursor2,
    } = list_sessions(
        &mut mcp,
        Some(cursor1),
        Some(2),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert!(data2.len() <= 2);
    for session in &data2 {
        assert_eq!(session.preview, "Hello");
        assert_eq!(session.model_provider, "mock_provider");
        assert!(session.created_at > 0);
        assert_eq!(session.updated_at, session.created_at);
        assert_eq!(session.cwd, PathBuf::from("/"));
        assert_eq!(session.cli_version, "0.0.0");
        assert_eq!(session.source, SessionSource::Cli);
        assert_eq!(session.git_info, None);
    }
    assert_eq!(cursor2, None, "expected nextCursor to be null on last page");

    Ok(())
}

#[tokio::test]
async fn session_list_respects_provider_filter() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    // Create rollouts under two providers.
    let _a = create_fake_rollout(
        savfox_home.path(),
        "2025-01-02T10-00-00",
        "2025-01-02T10:00:00Z",
        "X",
        Some("mock_provider"),
        None,
    )?; // mock_provider
    let _b = create_fake_rollout(
        savfox_home.path(),
        "2025-01-02T11-00-00",
        "2025-01-02T11:00:00Z",
        "X",
        Some("other_provider"),
        None,
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    // Filter to only other_provider; expect 1 item, nextCursor None.
    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["other_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert_eq!(data.len(), 1);
    assert_eq!(next_cursor, None);
    let session = &data[0];
    assert_eq!(session.preview, "X");
    assert_eq!(session.model_provider, "other_provider");
    let expected_ts = "2025-01-02T11:00:00Z"
        .parse::<arkret_canonical::Timestamp>()?
        .as_second();
    assert_eq!(session.created_at, expected_ts);
    assert_eq!(session.updated_at, expected_ts);
    assert_eq!(session.cwd, PathBuf::from("/"));
    assert_eq!(session.cli_version, "0.0.0");
    assert_eq!(session.source, SessionSource::Cli);
    assert_eq!(session.git_info, None);

    Ok(())
}

#[tokio::test]
async fn session_list_empty_source_kinds_defaults_to_interactive_only() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let cli_id = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "CLI",
        Some("mock_provider"),
        None,
    )?;
    let exec_id = create_fake_rollout_with_source(
        savfox_home.path(),
        "2025-02-01T11-00-00",
        "2025-02-01T11:00:00Z",
        "Exec",
        Some("mock_provider"),
        None,
        CoreSessionSource::Exec,
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        Some(Vec::new()),
        None,
    )
    .await?;

    assert_eq!(next_cursor, None);
    let ids: Vec<_> = data.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids, vec![cli_id.as_str()]);
    assert_ne!(cli_id, exec_id);
    assert_eq!(data[0].source, SessionSource::Cli);

    Ok(())
}

#[tokio::test]
async fn session_list_filters_by_source_kind_subagent_session_spawn() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let cli_id = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "CLI",
        Some("mock_provider"),
        None,
    )?;

    let parent_session_id = SessionId::from_string(&Uuid::new_v4().to_string())?;
    let subagent_id = create_fake_rollout_with_source(
        savfox_home.path(),
        "2025-02-01T11-00-00",
        "2025-02-01T11:00:00Z",
        "SubAgent",
        Some("mock_provider"),
        None,
        CoreSessionSource::SubAgent(SubAgentSource::SessionSpawn {
            parent_session_id,
            depth: 1,
        }),
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        Some(vec![SessionSourceKind::SubAgentSessionSpawn]),
        None,
    )
    .await?;

    assert_eq!(next_cursor, None);
    let ids: Vec<_> = data.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids, vec![subagent_id.as_str()]);
    assert_ne!(cli_id, subagent_id);
    assert!(matches!(data[0].source, SessionSource::SubAgent(_)));

    Ok(())
}

#[tokio::test]
async fn session_list_filters_by_subagent_variant() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let parent_session_id = SessionId::from_string(&Uuid::new_v4().to_string())?;

    let review_id = create_fake_rollout_with_source(
        savfox_home.path(),
        "2025-02-02T09-00-00",
        "2025-02-02T09:00:00Z",
        "Review",
        Some("mock_provider"),
        None,
        CoreSessionSource::SubAgent(SubAgentSource::Review),
    )?;
    let compact_id = create_fake_rollout_with_source(
        savfox_home.path(),
        "2025-02-02T10-00-00",
        "2025-02-02T10:00:00Z",
        "Compact",
        Some("mock_provider"),
        None,
        CoreSessionSource::SubAgent(SubAgentSource::Compact),
    )?;
    let spawn_id = create_fake_rollout_with_source(
        savfox_home.path(),
        "2025-02-02T11-00-00",
        "2025-02-02T11:00:00Z",
        "Spawn",
        Some("mock_provider"),
        None,
        CoreSessionSource::SubAgent(SubAgentSource::SessionSpawn {
            parent_session_id,
            depth: 1,
        }),
    )?;
    let other_id = create_fake_rollout_with_source(
        savfox_home.path(),
        "2025-02-02T12-00-00",
        "2025-02-02T12:00:00Z",
        "Other",
        Some("mock_provider"),
        None,
        CoreSessionSource::SubAgent(SubAgentSource::Other("custom".to_owned())),
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let review = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        Some(vec![SessionSourceKind::SubAgentReview]),
        None,
    )
    .await?;
    let review_ids: Vec<_> = review
        .data
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    assert_eq!(review_ids, vec![review_id.as_str()]);

    let compact = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        Some(vec![SessionSourceKind::SubAgentCompact]),
        None,
    )
    .await?;
    let compact_ids: Vec<_> = compact
        .data
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    assert_eq!(compact_ids, vec![compact_id.as_str()]);

    let spawn = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        Some(vec![SessionSourceKind::SubAgentSessionSpawn]),
        None,
    )
    .await?;
    let spawn_ids: Vec<_> = spawn
        .data
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    assert_eq!(spawn_ids, vec![spawn_id.as_str()]);

    let other = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        Some(vec![SessionSourceKind::SubAgentOther]),
        None,
    )
    .await?;
    let other_ids: Vec<_> = other
        .data
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    assert_eq!(other_ids, vec![other_id.as_str()]);

    Ok(())
}

#[tokio::test]
async fn session_list_fetches_until_limit_or_exhausted() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    // Newest 16 conversations belong to a different provider; the older 8 are the
    // only ones that match the filter. We request 8 so the server must keep
    // paging past the first two pages to reach the desired count.
    create_fake_rollouts(
        savfox_home.path(),
        24,
        |i| {
            if i < 16 {
                "skip_provider"
            } else {
                "target_provider"
            }
        },
        |i| timestamp_at(2025, 3, 30 - i as u32, 12, 0, 0),
        "Hello",
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    // Request 8 sessions for the target provider; the matches only start on the
    // third page so we rely on pagination to reach the limit.
    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(8),
        Some(vec!["target_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert_eq!(
        data.len(),
        8,
        "should keep paging until the requested count is filled"
    );
    assert!(
        data.iter()
            .all(|session| session.model_provider == "target_provider"),
        "all returned sessions must match the requested provider"
    );
    assert_eq!(
        next_cursor, None,
        "once the requested count is satisfied on the final page, nextCursor should be None"
    );

    Ok(())
}

#[tokio::test]
async fn session_list_enforces_max_limit() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    create_fake_rollouts(
        savfox_home.path(),
        105,
        |_| "mock_provider",
        |i| {
            let month = 5 + (i / 28);
            let day = (i % 28) + 1;
            timestamp_at(2025, month as u32, day as u32, 0, 0, 0)
        },
        "Hello",
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(200),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert_eq!(
        data.len(),
        100,
        "limit should be clamped to the maximum page size"
    );
    assert!(
        next_cursor.is_some(),
        "when more than the maximum exist, nextCursor should continue pagination"
    );

    Ok(())
}

#[tokio::test]
async fn session_list_stops_when_not_enough_filtered_results_exist() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    // Only the last 7 conversations match the provider filter; we ask for 10 to
    // ensure the server exhausts pagination without looping forever.
    create_fake_rollouts(
        savfox_home.path(),
        22,
        |i| {
            if i < 15 {
                "skip_provider"
            } else {
                "target_provider"
            }
        },
        |i| timestamp_at(2025, 4, 28 - i as u32, 8, 0, 0),
        "Hello",
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    // Request more sessions than exist after filtering; expect all matches to be
    // returned with nextCursor None.
    let SessionListResponse { data, next_cursor } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["target_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert_eq!(
        data.len(),
        7,
        "all available filtered sessions should be returned"
    );
    assert!(
        data.iter()
            .all(|session| session.model_provider == "target_provider"),
        "results should still respect the provider filter"
    );
    assert_eq!(
        next_cursor, None,
        "when results are exhausted before reaching the limit, nextCursor should be None"
    );

    Ok(())
}

#[tokio::test]
async fn session_list_includes_git_info() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let git_info = CoreGitInfo {
        commit_hash: Some("abc123".to_owned()),
        branch: Some("main".to_owned()),
        repository_url: Some("https://example.com/repo.git".to_owned()),
    };
    let conversation_id = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T09-00-00",
        "2025-02-01T09:00:00Z",
        "Git info preview",
        Some("mock_provider"),
        Some(git_info),
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    let session = data
        .iter()
        .find(|t| t.id == conversation_id)
        .expect("expected session for created rollout");

    let expected_git = ApiGitInfo {
        sha: Some("abc123".to_owned()),
        branch: Some("main".to_owned()),
        origin_url: Some("https://example.com/repo.git".to_owned()),
    };
    assert_eq!(session.git_info, Some(expected_git));
    assert_eq!(session.source, SessionSource::Cli);
    assert_eq!(session.cwd, PathBuf::from("/"));
    assert_eq!(session.cli_version, "0.0.0");

    Ok(())
}

#[tokio::test]
async fn session_list_default_sorts_by_created_at() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let id_a = create_fake_rollout(
        savfox_home.path(),
        "2025-01-02T12-00-00",
        "2025-01-02T12:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_b = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T13-00-00",
        "2025-01-01T13:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_c = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T12-00-00",
        "2025-01-01T12:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions_with_sort(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
        None,
    )
    .await?;

    let ids: Vec<_> = data.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids, vec![id_a.as_str(), id_b.as_str(), id_c.as_str()]);

    Ok(())
}

#[tokio::test]
async fn session_list_sort_updated_at_orders_by_mtime() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let id_old = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T10-00-00",
        "2025-01-01T10:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_mid = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T11-00-00",
        "2025-01-01T11:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_new = create_fake_rollout(
        savfox_home.path(),
        "2025-01-01T12-00-00",
        "2025-01-01T12:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-01-01T10-00-00", &id_old).as_path(),
        "2025-01-03T00:00:00Z",
    )?;
    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-01-01T11-00-00", &id_mid).as_path(),
        "2025-01-02T00:00:00Z",
    )?;
    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-01-01T12-00-00", &id_new).as_path(),
        "2025-01-01T00:00:00Z",
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions_with_sort(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        Some(SessionSortKey::UpdatedAt),
        None,
    )
    .await?;

    let ids: Vec<_> = data.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids, vec![id_old.as_str(), id_mid.as_str(), id_new.as_str()]);

    Ok(())
}

#[tokio::test]
async fn session_list_updated_at_paginates_with_cursor() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let id_a = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_b = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T11-00-00",
        "2025-02-01T11:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_c = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T12-00-00",
        "2025-02-01T12:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-02-01T10-00-00", &id_a).as_path(),
        "2025-02-03T00:00:00Z",
    )?;
    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-02-01T11-00-00", &id_b).as_path(),
        "2025-02-02T00:00:00Z",
    )?;
    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-02-01T12-00-00", &id_c).as_path(),
        "2025-02-01T00:00:00Z",
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse {
        data: page1,
        next_cursor: cursor1,
    } = list_sessions_with_sort(
        &mut mcp,
        None,
        Some(2),
        Some(vec!["mock_provider".to_owned()]),
        None,
        Some(SessionSortKey::UpdatedAt),
        None,
    )
    .await?;
    let ids_page1: Vec<_> = page1.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids_page1, vec![id_a.as_str(), id_b.as_str()]);
    let cursor1 = cursor1.expect("expected nextCursor on first page");

    let SessionListResponse {
        data: page2,
        next_cursor: cursor2,
    } = list_sessions_with_sort(
        &mut mcp,
        Some(cursor1),
        Some(2),
        Some(vec!["mock_provider".to_owned()]),
        None,
        Some(SessionSortKey::UpdatedAt),
        None,
    )
    .await?;
    let ids_page2: Vec<_> = page2.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids_page2, vec![id_c.as_str()]);
    assert_eq!(cursor2, None);

    Ok(())
}

#[tokio::test]
async fn session_list_created_at_tie_breaks_by_uuid() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let id_a = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_b = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;

    let ids: Vec<_> = data.iter().map(|session| session.id.as_str()).collect();
    let mut expected = [id_a, id_b];
    expected.sort_by_key(|id| Reverse(Uuid::parse_str(id).expect("uuid should parse")));
    let expected: Vec<_> = expected.iter().map(String::as_str).collect();
    assert_eq!(ids, expected);

    Ok(())
}

#[tokio::test]
async fn session_list_updated_at_tie_breaks_by_uuid() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let id_a = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;
    let id_b = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T11-00-00",
        "2025-02-01T11:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    let updated_at = "2025-02-03T00:00:00Z";
    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-02-01T10-00-00", &id_a).as_path(),
        updated_at,
    )?;
    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-02-01T11-00-00", &id_b).as_path(),
        updated_at,
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions_with_sort(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        Some(SessionSortKey::UpdatedAt),
        None,
    )
    .await?;

    let ids: Vec<_> = data.iter().map(|session| session.id.as_str()).collect();
    let mut expected = [id_a, id_b];
    expected.sort_by_key(|id| Reverse(Uuid::parse_str(id).expect("uuid should parse")));
    let expected: Vec<_> = expected.iter().map(String::as_str).collect();
    assert_eq!(ids, expected);

    Ok(())
}

#[tokio::test]
async fn session_list_updated_at_uses_mtime() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let session_id = create_fake_rollout(
        savfox_home.path(),
        "2025-02-01T10-00-00",
        "2025-02-01T10:00:00Z",
        "Hello",
        Some("mock_provider"),
        None,
    )?;

    set_rollout_mtime(
        rollout_path(savfox_home.path(), "2025-02-01T10-00-00", &session_id).as_path(),
        "2025-02-05T00:00:00Z",
    )?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions_with_sort(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        Some(SessionSortKey::UpdatedAt),
        None,
    )
    .await?;

    let session = data
        .iter()
        .find(|item| item.id == session_id)
        .expect("expected session for created rollout");
    let expected_created = "2025-02-01T10:00:00Z"
        .parse::<arkret_canonical::Timestamp>()?
        .as_second();
    let expected_updated = "2025-02-05T00:00:00Z"
        .parse::<arkret_canonical::Timestamp>()?
        .as_second();
    assert_eq!(session.created_at, expected_created);
    assert_eq!(session.updated_at, expected_updated);

    Ok(())
}

#[tokio::test]
async fn session_list_archived_filter() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let active_id = create_fake_rollout(
        savfox_home.path(),
        "2025-03-01T10-00-00",
        "2025-03-01T10:00:00Z",
        "Active",
        Some("mock_provider"),
        None,
    )?;
    let archived_id = create_fake_rollout(
        savfox_home.path(),
        "2025-03-01T09-00-00",
        "2025-03-01T09:00:00Z",
        "Archived",
        Some("mock_provider"),
        None,
    )?;

    let archived_dir = savfox_home.path().join(ARCHIVED_SESSIONS_SUBDIR);
    fs::create_dir_all(&archived_dir)?;
    let archived_source = rollout_path(savfox_home.path(), "2025-03-01T09-00-00", &archived_id);
    let archived_dest = archived_dir.join(
        archived_source
            .file_name()
            .expect("archived rollout should have a file name"),
    );
    fs::rename(&archived_source, &archived_dest)?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let SessionListResponse { data, .. } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        None,
    )
    .await?;
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].id, active_id);

    let SessionListResponse { data, .. } = list_sessions(
        &mut mcp,
        None,
        Some(10),
        Some(vec!["mock_provider".to_owned()]),
        None,
        Some(true),
    )
    .await?;
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].id, archived_id);

    Ok(())
}

#[tokio::test]
async fn session_list_invalid_cursor_returns_error() -> Result<()> {
    let savfox_home = TempDir::new()?;
    create_minimal_config(savfox_home.path())?;

    let mut mcp = init_mcp(savfox_home.path()).await?;

    let request_id = mcp
        .send_session_list_request(savfox_app_server_protocol::SessionListParams {
            cursor: Some("not-a-cursor".to_owned()),
            limit: Some(2),
            sort_key: None,
            model_providers: Some(vec!["mock_provider".to_owned()]),
            source_kinds: None,
            archived: None,
        })
        .await?;
    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;
    assert_eq!(error.error.code, -32600);
    assert_eq!(error.error.message, "invalid cursor: not-a-cursor");

    Ok(())
}
