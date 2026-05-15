use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow};
use reqwest::{
    blocking::Client,
    header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT},
};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use simple_database::{ColumnDef, ColumnSort, IndexSpec, SimpleDatabase, TableConfig};

const GITHUB_API: &str = "https://api.github.com";
const GITHUB_GRAPHQL: &str = "https://api.github.com/graphql";

pub struct GithubRepoState {
    pub database: SimpleDatabase,
    pub items: TableConfig,
    pub full_name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct GithubSyncSummary {
    pub owner: String,
    pub name: String,
    pub full_name: String,
    pub database_path: String,
    pub issues: usize,
    pub pull_requests: usize,
    pub discussions: usize,
    pub discussions_skipped: bool,
    pub total_items: usize,
    pub synced_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSpec {
    pub owner: String,
    pub name: String,
}

impl RepoSpec {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

pub fn parse_repo_spec(input: &str) -> anyhow::Result<RepoSpec> {
    let trimmed = input.trim().trim_end_matches('/');
    let path = if let Some(path) = trimmed.strip_prefix("https://github.com/") {
        path
    } else if let Some(path) = trimmed.strip_prefix("http://github.com/") {
        path
    } else {
        trimmed
    };
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let owner = parts
        .next()
        .ok_or_else(|| anyhow!("repository must be owner/repo"))?;
    let name = parts
        .next()
        .ok_or_else(|| anyhow!("repository must be owner/repo"))?;
    if parts.next().is_some() {
        return Err(anyhow!(
            "repository must be owner/repo or a GitHub repo URL"
        ));
    }
    validate_repo_segment(owner)?;
    validate_repo_segment(name)?;
    Ok(RepoSpec {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

pub fn repo_database_path(app_data_dir: &Path, spec: &RepoSpec) -> PathBuf {
    app_data_dir.join("github-repos").join(format!(
        "{}__{}.sqlite",
        sanitize_path_segment(&spec.owner),
        sanitize_path_segment(&spec.name)
    ))
}

pub fn github_items_table() -> TableConfig {
    TableConfig::new("github_items", "id")
        .column(ColumnDef::new("id", "TEXT").primary_key())
        .column(ColumnDef::new("kind", "TEXT").not_null())
        .column(ColumnDef::new("number", "INTEGER").not_null())
        .column(ColumnDef::new("title", "TEXT").not_null())
        .column(ColumnDef::new("state", "TEXT").not_null())
        .column(ColumnDef::new("author", "TEXT").not_null())
        .column(ColumnDef::new("comments", "INTEGER").not_null())
        .column(ColumnDef::new("created_at", "TEXT").not_null())
        .column(ColumnDef::new("updated_at", "TEXT").not_null())
        .column(ColumnDef::new("closed_at", "TEXT"))
        .column(ColumnDef::new("url", "TEXT").not_null())
        .column(ColumnDef::new("group_key", "TEXT").not_null())
        .column(ColumnDef::new("sort_key", "TEXT").not_null())
        .column(ColumnDef::new("raw_json", "TEXT").not_null())
        .group_by(ColumnSort::asc("group_key"))
        .order_by(ColumnSort::desc("sort_key"))
        .index(IndexSpec::new(
            "idx_github_items_group_order",
            vec![ColumnSort::asc("group_key"), ColumnSort::desc("sort_key")],
        ))
}

pub fn open_repo_state(app_data_dir: &Path, spec: &RepoSpec) -> anyhow::Result<GithubRepoState> {
    let database_path = repo_database_path(app_data_dir, spec);
    let database = SimpleDatabase::open(&database_path)?;
    let items = github_items_table();
    database.create_table(&items)?;
    Ok(GithubRepoState {
        database,
        items,
        full_name: spec.full_name(),
    })
}

pub fn sync_repository(
    app_data_dir: PathBuf,
    repo: &str,
    token: Option<String>,
) -> anyhow::Result<(GithubRepoState, GithubSyncSummary)> {
    let spec = parse_repo_spec(repo)?;
    let database_path = repo_database_path(&app_data_dir, &spec);
    if let Some(parent) = database_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let client = github_client(token.as_deref())?;
    let repo_json = rest_get(
        &client,
        token.as_deref(),
        &format!("{GITHUB_API}/repos/{}/{}", spec.owner, spec.name),
    )
    .with_context(|| format!("failed to fetch {}", spec.full_name()))?;
    let issue_json = rest_get_pages(
        &client,
        token.as_deref(),
        &format!(
            "{GITHUB_API}/repos/{}/{}/issues?state=all&per_page=100",
            spec.owner, spec.name
        ),
    )?;
    let pull_json = rest_get_pages(
        &client,
        token.as_deref(),
        &format!(
            "{GITHUB_API}/repos/{}/{}/pulls?state=all&per_page=100",
            spec.owner, spec.name
        ),
    )?;
    let (discussion_json, discussions_skipped) =
        if token.as_deref().is_some_and(|value| !value.is_empty()) {
            (
                fetch_discussions(&client, token.as_deref().unwrap(), &spec)?,
                false,
            )
        } else {
            (Vec::new(), true)
        };

    write_repo_database(
        &database_path,
        &spec,
        &repo_json,
        &issue_json,
        &pull_json,
        &discussion_json,
    )?;

    let state = open_repo_state(&app_data_dir, &spec)?;
    let issues = issue_json
        .iter()
        .filter(|item| item.get("pull_request").is_none())
        .count();
    let pull_requests = pull_json.len();
    let discussions = discussion_json.len();
    let summary = GithubSyncSummary {
        owner: spec.owner,
        name: spec.name,
        full_name: state.full_name.clone(),
        database_path: database_path.display().to_string(),
        issues,
        pull_requests,
        discussions,
        discussions_skipped,
        total_items: issues + pull_requests + discussions,
        synced_at: unix_timestamp().to_string(),
    };
    Ok((state, summary))
}

fn github_client(token: Option<&str>) -> anyhow::Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("SimpleDatabaseRustDemo"),
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    if let Some(token) = token.filter(|value| !value.is_empty()) {
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
    }
    Ok(Client::builder().default_headers(headers).build()?)
}

fn rest_get(client: &Client, token: Option<&str>, url: &str) -> anyhow::Result<Value> {
    let mut request = client.get(url);
    if let Some(token) = token.filter(|value| !value.is_empty()) {
        request = request.bearer_auth(token);
    }
    let response = request.send()?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("GitHub request failed ({status}) for {url}"));
    }
    Ok(response.json()?)
}

fn rest_get_pages(
    client: &Client,
    token: Option<&str>,
    base_url: &str,
) -> anyhow::Result<Vec<Value>> {
    let mut output = Vec::new();
    let separator = if base_url.contains('?') { "&" } else { "?" };
    for page in 1.. {
        let page_json = rest_get(client, token, &format!("{base_url}{separator}page={page}"))?;
        let items = page_json
            .as_array()
            .ok_or_else(|| anyhow!("expected GitHub list response"))?;
        let count = items.len();
        output.extend(items.iter().cloned());
        if count < 100 {
            break;
        }
    }
    Ok(output)
}

fn fetch_discussions(client: &Client, token: &str, spec: &RepoSpec) -> anyhow::Result<Vec<Value>> {
    let mut output = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let query = r#"
query RepoDiscussions($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    discussions(first: 100, after: $after, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage endCursor }
      nodes {
        id
        number
        title
        url
        createdAt
        updatedAt
        author { login }
        category { name }
        comments { totalCount }
      }
    }
  }
}
"#;
        let response = client
            .post(GITHUB_GRAPHQL)
            .bearer_auth(token)
            .json(&json!({
                "query": query,
                "variables": {
                    "owner": spec.owner,
                    "name": spec.name,
                    "after": cursor.clone(),
                }
            }))
            .send()?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("GitHub discussions request failed ({status})"));
        }
        let json: Value = response.json()?;
        if let Some(errors) = json.get("errors") {
            return Err(anyhow!("GitHub discussions request failed: {errors}"));
        }
        let discussions = &json["data"]["repository"]["discussions"];
        let nodes = discussions["nodes"]
            .as_array()
            .ok_or_else(|| anyhow!("expected discussions nodes"))?;
        output.extend(nodes.iter().cloned());
        if !discussions["pageInfo"]["hasNextPage"]
            .as_bool()
            .unwrap_or(false)
        {
            break;
        }
        cursor = discussions["pageInfo"]["endCursor"]
            .as_str()
            .map(ToString::to_string);
    }
    Ok(output)
}

fn write_repo_database(
    database_path: &Path,
    spec: &RepoSpec,
    repo_json: &Value,
    issues: &[Value],
    pulls: &[Value],
    discussions: &[Value],
) -> anyhow::Result<()> {
    let mut connection = Connection::open(database_path)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    create_github_schema(&connection)?;
    let tx = connection.transaction()?;
    tx.execute_batch(
        r#"
DELETE FROM github_repository;
DELETE FROM github_issues;
DELETE FROM github_pull_requests;
DELETE FROM github_discussions;
DELETE FROM github_items;
"#,
    )?;
    tx.execute(
        r#"
INSERT INTO github_repository (
  full_name, owner, name, description, default_branch, stars, forks,
  open_issues_count, url, synced_at, raw_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
"#,
        params![
            spec.full_name(),
            &spec.owner,
            &spec.name,
            string_value(repo_json, "description"),
            string_value(repo_json, "default_branch"),
            int_value(repo_json, "stargazers_count"),
            int_value(repo_json, "forks_count"),
            int_value(repo_json, "open_issues_count"),
            string_value(repo_json, "html_url"),
            unix_timestamp().to_string(),
            repo_json.to_string(),
        ],
    )?;

    for issue in issues
        .iter()
        .filter(|item| item.get("pull_request").is_none())
    {
        insert_issue(&tx, issue)?;
        insert_item(&tx, "issue", issue, "Issues")?;
    }
    for pull in pulls {
        insert_pull_request(&tx, pull)?;
        insert_item(&tx, "pull_request", pull, "Pull requests")?;
    }
    for discussion in discussions {
        insert_discussion(&tx, discussion)?;
        insert_item(&tx, "discussion", discussion, "Discussions")?;
    }
    tx.commit()?;
    Ok(())
}

pub fn create_github_schema(connection: &Connection) -> anyhow::Result<()> {
    connection.execute_batch(
        r#"
CREATE TABLE IF NOT EXISTS github_repository (
  full_name TEXT PRIMARY KEY,
  owner TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT,
  default_branch TEXT,
  stars INTEGER NOT NULL,
  forks INTEGER NOT NULL,
  open_issues_count INTEGER NOT NULL,
  url TEXT NOT NULL,
  synced_at TEXT NOT NULL,
  raw_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS github_issues (
  id INTEGER PRIMARY KEY,
  number INTEGER NOT NULL,
  title TEXT NOT NULL,
  state TEXT NOT NULL,
  author TEXT NOT NULL,
  comments INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  closed_at TEXT,
  url TEXT NOT NULL,
  raw_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS github_pull_requests (
  id INTEGER PRIMARY KEY,
  number INTEGER NOT NULL,
  title TEXT NOT NULL,
  state TEXT NOT NULL,
  author TEXT NOT NULL,
  comments INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  closed_at TEXT,
  merged_at TEXT,
  url TEXT NOT NULL,
  raw_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS github_discussions (
  id TEXT PRIMARY KEY,
  number INTEGER NOT NULL,
  title TEXT NOT NULL,
  category TEXT NOT NULL,
  author TEXT NOT NULL,
  comments INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  url TEXT NOT NULL,
  raw_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS github_items (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  number INTEGER NOT NULL,
  title TEXT NOT NULL,
  state TEXT NOT NULL,
  author TEXT NOT NULL,
  comments INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  closed_at TEXT,
  url TEXT NOT NULL,
  group_key TEXT NOT NULL,
  sort_key TEXT NOT NULL,
  raw_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_github_items_group_order
ON github_items(group_key ASC, sort_key DESC);
"#,
    )?;
    Ok(())
}

fn insert_issue(tx: &rusqlite::Transaction<'_>, issue: &Value) -> anyhow::Result<()> {
    tx.execute(
        r#"
INSERT OR REPLACE INTO github_issues (
  id, number, title, state, author, comments, created_at, updated_at,
  closed_at, url, raw_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
"#,
        params![
            int_value(issue, "id"),
            int_value(issue, "number"),
            string_value(issue, "title"),
            string_value(issue, "state"),
            login_value(issue),
            int_value(issue, "comments"),
            string_value(issue, "created_at"),
            string_value(issue, "updated_at"),
            optional_string_value(issue, "closed_at"),
            string_value(issue, "html_url"),
            issue.to_string(),
        ],
    )?;
    Ok(())
}

fn insert_pull_request(tx: &rusqlite::Transaction<'_>, pull: &Value) -> anyhow::Result<()> {
    tx.execute(
        r#"
INSERT OR REPLACE INTO github_pull_requests (
  id, number, title, state, author, comments, created_at, updated_at,
  closed_at, merged_at, url, raw_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
"#,
        params![
            int_value(pull, "id"),
            int_value(pull, "number"),
            string_value(pull, "title"),
            string_value(pull, "state"),
            login_value(pull),
            int_value(pull, "comments"),
            string_value(pull, "created_at"),
            string_value(pull, "updated_at"),
            optional_string_value(pull, "closed_at"),
            optional_string_value(pull, "merged_at"),
            string_value(pull, "html_url"),
            pull.to_string(),
        ],
    )?;
    Ok(())
}

fn insert_discussion(tx: &rusqlite::Transaction<'_>, discussion: &Value) -> anyhow::Result<()> {
    tx.execute(
        r#"
INSERT OR REPLACE INTO github_discussions (
  id, number, title, category, author, comments, created_at, updated_at,
  url, raw_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
"#,
        params![
            string_value(discussion, "id"),
            int_value(discussion, "number"),
            string_value(discussion, "title"),
            discussion["category"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            discussion["author"]["login"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            discussion["comments"]["totalCount"].as_i64().unwrap_or(0),
            string_value(discussion, "createdAt"),
            string_value(discussion, "updatedAt"),
            string_value(discussion, "url"),
            discussion.to_string(),
        ],
    )?;
    Ok(())
}

fn insert_item(
    tx: &rusqlite::Transaction<'_>,
    kind: &str,
    value: &Value,
    group_prefix: &str,
) -> anyhow::Result<()> {
    let state = if kind == "discussion" {
        value["category"]["name"].as_str().unwrap_or("Discussion")
    } else {
        value["state"].as_str().unwrap_or("unknown")
    };
    let updated_at = if kind == "discussion" {
        string_value(value, "updatedAt")
    } else {
        string_value(value, "updated_at")
    };
    let created_at = if kind == "discussion" {
        string_value(value, "createdAt")
    } else {
        string_value(value, "created_at")
    };
    let url = if kind == "discussion" {
        string_value(value, "url")
    } else {
        string_value(value, "html_url")
    };
    let author = if kind == "discussion" {
        value["author"]["login"].as_str().unwrap_or("").to_string()
    } else {
        login_value(value)
    };
    let comments = if kind == "discussion" {
        value["comments"]["totalCount"].as_i64().unwrap_or(0)
    } else {
        int_value(value, "comments")
    };
    tx.execute(
        r#"
INSERT OR REPLACE INTO github_items (
  id, kind, number, title, state, author, comments, created_at, updated_at,
  closed_at, url, group_key, sort_key, raw_json
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
"#,
        params![
            format!("{kind}:{}", int_or_string_id(value)),
            kind,
            int_value(value, "number"),
            string_value(value, "title"),
            state,
            author,
            comments,
            created_at,
            updated_at,
            optional_string_value(value, "closed_at"),
            url,
            format!("{group_prefix} · {state}"),
            updated_at,
            value.to_string(),
        ],
    )?;
    Ok(())
}

fn validate_repo_segment(value: &str) -> anyhow::Result<()> {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    {
        Ok(())
    } else {
        Err(anyhow!("invalid repository segment: {value}"))
    }
}

fn sanitize_path_segment(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn string_value(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_string()
}

fn optional_string_value(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(ToString::to_string)
}

fn int_value(value: &Value, key: &str) -> i64 {
    value[key].as_i64().unwrap_or(0)
}

fn login_value(value: &Value) -> String {
    value["user"]["login"].as_str().unwrap_or("").to_string()
}

fn int_or_string_id(value: &Value) -> String {
    value["id"]
        .as_i64()
        .map(|id| id.to_string())
        .or_else(|| value["id"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| int_value(value, "number").to_string())
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_names_and_urls() {
        assert_eq!(
            parse_repo_spec("owner/repo").unwrap(),
            RepoSpec {
                owner: "owner".to_string(),
                name: "repo".to_string()
            }
        );
        assert_eq!(
            parse_repo_spec("https://github.com/github/docs").unwrap(),
            RepoSpec {
                owner: "github".to_string(),
                name: "docs".to_string()
            }
        );
        assert!(parse_repo_spec("bad").is_err());
        assert!(parse_repo_spec("owner/repo/extra").is_err());
    }

    #[test]
    fn per_repo_database_paths_are_distinct() {
        let root = PathBuf::from("/tmp/simple-db");
        let first = repo_database_path(&root, &parse_repo_spec("owner/one").unwrap());
        let second = repo_database_path(&root, &parse_repo_spec("owner/two").unwrap());
        assert_ne!(first, second);
        assert!(first.ends_with("github-repos/owner__one.sqlite"));
    }

    #[test]
    fn github_schema_supports_grouped_items() {
        let connection = Connection::open_in_memory().unwrap();
        create_github_schema(&connection).unwrap();
        let issue = json!({
            "id": 10,
            "number": 1,
            "title": "Render issue rows",
            "state": "open",
            "user": { "login": "octocat" },
            "comments": 2,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-02T00:00:00Z",
            "closed_at": null,
            "html_url": "https://github.com/owner/repo/issues/1"
        });
        let tx = connection.unchecked_transaction().unwrap();
        insert_item(&tx, "issue", &issue, "Issues").unwrap();
        tx.commit().unwrap();

        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM github_items", [], |row| row.get(0))
            .unwrap();
        let group: String = connection
            .query_row("SELECT group_key FROM github_items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(group, "Issues · open");
    }
}
