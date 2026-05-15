mod github;

use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};

use rusqlite::Connection as RawConnection;
use serde::Serialize;
use simple_database::{
    BindValue, CacheConfig, CacheStats, ChangeSet, ColumnDef, ColumnSort, Group, GroupInfo,
    IndexSpec, RowObject, SimpleDatabase, TableConfig,
};
use sysinfo::{Pid, System};
use tauri::{Emitter, Manager, State};

const MILLION_CONTACTS_COUNT: usize = 1_000_000;

struct DemoState {
    database: SimpleDatabase,
    database_path: PathBuf,
    app_data_dir: PathBuf,
    contacts: TableConfig,
    million_contacts: TableConfig,
    songs: TableConfig,
    github_repo: Option<github::GithubRepoState>,
}

struct DebugMetricsState {
    pid: Pid,
    system: System,
}

#[derive(Clone, Debug, Serialize)]
struct DebugMetrics {
    process_cpu_percent: f32,
    process_memory_bytes: u64,
    process_virtual_memory_bytes: u64,
    total_memory_bytes: u64,
    used_memory_bytes: u64,
    cpu_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct DatasetInfo {
    id: &'static str,
    label: &'static str,
    detail: &'static str,
}

impl DemoState {
    fn with_database_path(app_data_dir: PathBuf, database_path: PathBuf) -> anyhow::Result<Self> {
        let database = SimpleDatabase::open(&database_path)?;
        let contacts = contacts_table();
        let million_contacts = million_contacts_table();
        let songs = songs_table();
        database.create_table(&contacts)?;
        database.create_table(&million_contacts)?;
        database.create_table(&songs)?;

        let state = Self {
            database,
            database_path,
            app_data_dir,
            contacts,
            million_contacts,
            songs,
            github_repo: None,
        };
        state.seed_if_needed()?;
        Ok(state)
    }

    fn ensure_dataset(&self, dataset: &str) -> anyhow::Result<usize> {
        match dataset {
            "contacts" => Ok(self.database.object_count(&self.contacts, None)?),
            "songs" => Ok(self.database.object_count(&self.songs, None)?),
            "million_contacts" => self.ensure_million_contacts(),
            "github:issues" | "github:pull_requests" | "github:discussions" => {
                let context = self.dataset_context(dataset, None)?;
                Ok(context
                    .database
                    .object_count(context.table, context.group_info.as_ref())?)
            }
            other => anyhow::bail!("unknown dataset: {other}"),
        }
    }

    fn dataset_context(
        &self,
        dataset: &str,
        search: Option<&str>,
    ) -> anyhow::Result<DatasetContext<'_>> {
        match dataset {
            "contacts" => Ok(DatasetContext {
                database: &self.database,
                table: &self.contacts,
                group_info: search_group_info(search, &["display_name", "email", "phone_number"]),
            }),
            "million_contacts" => Ok(DatasetContext {
                database: &self.database,
                table: &self.million_contacts,
                group_info: search_group_info(search, &["display_name", "email", "phone_number"]),
            }),
            "songs" => Ok(DatasetContext {
                database: &self.database,
                table: &self.songs,
                group_info: search_group_info(search, &["title", "artist"]),
            }),
            "github:issues" => self.github_context("issue", search),
            "github:pull_requests" => self.github_context("pull_request", search),
            "github:discussions" => self.github_context("discussion", search),
            other => anyhow::bail!("unknown dataset: {other}"),
        }
    }

    fn github_context(
        &self,
        kind: &str,
        search: Option<&str>,
    ) -> anyhow::Result<DatasetContext<'_>> {
        let repo = self
            .github_repo
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("sync a GitHub repository first"))?;
        let mut group_info = GroupInfo::new().with_param("kind", kind);
        group_info.add_filter("kind = @kind");
        if let Some(search) = normalized_search(search) {
            group_info.set_param("search", format!("%{search}%"));
            group_info.add_filter(
                "(title LIKE @search OR author LIKE @search OR state LIKE @search OR CAST(number AS TEXT) LIKE @search)",
            );
        }
        Ok(DatasetContext {
            database: &repo.database,
            table: &repo.items,
            group_info: Some(group_info),
        })
    }

    fn ensure_million_contacts(&self) -> anyhow::Result<usize> {
        let existing = self.database.object_count(&self.million_contacts, None)?;
        if existing == MILLION_CONTACTS_COUNT {
            return Ok(existing);
        }

        self.database.execute(
            &format!(
                "DELETE FROM {}",
                quote_identifier(&self.million_contacts.name)
            ),
            &[],
        )?;
        seed_large_contacts(
            &self.database_path,
            &self.million_contacts.name,
            MILLION_CONTACTS_COUNT,
        )?;
        self.database.clear_memory();
        Ok(MILLION_CONTACTS_COUNT)
    }

    fn seed_if_needed(&self) -> anyhow::Result<()> {
        if self.database.object_count(&self.contacts, None)? == 0 {
            self.database
                .insert_all(&self.contacts, sample_contacts())?;
        }
        if self.database.object_count(&self.songs, None)? == 0 {
            self.database.insert_all(&self.songs, sample_songs())?;
        }
        self.database.clear_memory();
        Ok(())
    }
}

impl DebugMetricsState {
    fn new() -> Self {
        let pid = Pid::from_u32(std::process::id());
        let mut system = System::new_all();
        system.refresh_process(pid);
        Self { pid, system }
    }

    fn snapshot(&mut self) -> anyhow::Result<DebugMetrics> {
        self.system.refresh_memory();
        self.system.refresh_cpu();
        if !self.system.refresh_process(self.pid) {
            anyhow::bail!("current process metrics are unavailable");
        }
        let process = self
            .system
            .process(self.pid)
            .ok_or_else(|| anyhow::anyhow!("current process metrics are unavailable"))?;

        Ok(DebugMetrics {
            process_cpu_percent: process.cpu_usage(),
            process_memory_bytes: process.memory(),
            process_virtual_memory_bytes: process.virtual_memory(),
            total_memory_bytes: self.system.total_memory(),
            used_memory_bytes: self.system.used_memory(),
            cpu_count: self.system.cpus().len(),
        })
    }
}

struct DatasetContext<'a> {
    database: &'a SimpleDatabase,
    table: &'a TableConfig,
    group_info: Option<GroupInfo>,
}

#[tauri::command]
fn datasets() -> Vec<DatasetInfo> {
    vec![
        DatasetInfo {
            id: "contacts",
            label: "Contacts",
            detail: "Grouped by last-name initial and sorted by last name",
        },
        DatasetInfo {
            id: "million_contacts",
            label: "1M Contacts",
            detail: "Lazy-generated 1,000,000 row SQLite table grouped A-Z",
        },
        DatasetInfo {
            id: "songs",
            label: "Songs",
            detail: "Grouped by title initial and sorted by normalized title",
        },
    ]
}

#[tauri::command]
fn ensure_dataset(
    dataset: String,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<usize, String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    state
        .ensure_dataset(&dataset)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn groups(
    dataset: String,
    search: Option<String>,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<Vec<Group>, String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    let context = state
        .dataset_context(&dataset, search.as_deref())
        .map_err(|error| error.to_string())?;
    context
        .database
        .groups(context.table, context.group_info.as_ref())
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn rows(
    dataset: String,
    section: usize,
    offset: usize,
    limit: usize,
    search: Option<String>,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<Vec<RowObject>, String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    let context = state
        .dataset_context(&dataset, search.as_deref())
        .map_err(|error| error.to_string())?;
    context
        .database
        .row_window(
            context.table,
            context.group_info.as_ref(),
            section,
            offset,
            limit,
        )
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn cache_stats(state: State<'_, Mutex<DemoState>>) -> std::result::Result<CacheStats, String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    Ok(state.database.cache_stats())
}

#[tauri::command]
fn debug_metrics(
    state: State<'_, Mutex<DebugMetricsState>>,
) -> std::result::Result<DebugMetrics, String> {
    let mut state = state
        .lock()
        .map_err(|_| "debug metrics mutex poisoned".to_string())?;
    state.snapshot().map_err(|error| error.to_string())
}

#[tauri::command]
fn set_cache_config(
    row_limit: usize,
    object_limit: usize,
    group_limit: usize,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<CacheStats, String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    state
        .database
        .set_cache_config(CacheConfig {
            row_limit,
            object_limit,
            group_limit,
        })
        .map_err(|error| error.to_string())?;
    Ok(state.database.cache_stats())
}

#[tauri::command]
fn add_sample_item(
    dataset: String,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<ChangeSet, String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    match dataset.as_str() {
        "contacts" => {
            let count = state
                .database
                .object_count(&state.contacts, None)
                .map_err(|error| error.to_string())?;
            state
                .database
                .insert(&state.contacts, generated_contact(count + 1))
                .map_err(|error| error.to_string())
        }
        "million_contacts" => {
            let count = state
                .database
                .object_count(&state.million_contacts, None)
                .map_err(|error| error.to_string())?;
            state
                .database
                .insert(&state.million_contacts, generated_contact(count + 1))
                .map_err(|error| error.to_string())
        }
        "songs" => {
            let count = state
                .database
                .object_count(&state.songs, None)
                .map_err(|error| error.to_string())?;
            state
                .database
                .insert(&state.songs, generated_song(count + 1))
                .map_err(|error| error.to_string())
        }
        "github:issues" | "github:pull_requests" | "github:discussions" => {
            Err("GitHub sample rows come from repository sync".to_string())
        }
        other => Err(format!("unknown dataset: {other}")),
    }
}

#[tauri::command]
fn reseed_dataset(
    dataset: String,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<(), String> {
    let state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    if dataset.starts_with("github:") {
        return Err("Use Sync GitHub repo to refresh GitHub data".to_string());
    }
    let context = state
        .dataset_context(&dataset, None)
        .map_err(|error| error.to_string())?;
    context
        .database
        .execute(&format!("DELETE FROM \"{}\"", context.table.name), &[])
        .map_err(|error| error.to_string())?;
    let rows = match dataset.as_str() {
        "contacts" => sample_contacts(),
        "million_contacts" => {
            state
                .ensure_million_contacts()
                .map_err(|error| error.to_string())?;
            return Ok(());
        }
        "songs" => sample_songs(),
        other => return Err(format!("unknown dataset: {other}")),
    };
    state
        .database
        .insert_all(context.table, rows)
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
fn sync_github_repo(
    repo: String,
    token: Option<String>,
    state: State<'_, Mutex<DemoState>>,
) -> std::result::Result<github::GithubSyncSummary, String> {
    let mut state = state
        .lock()
        .map_err(|_| "state mutex poisoned".to_string())?;
    let (repo_state, summary) = github::sync_repository(state.app_data_dir.clone(), &repo, token)
        .map_err(|error| error.to_string())?;
    state.github_repo = Some(repo_state);
    Ok(summary)
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let database_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&database_dir)?;
            let state = DemoState::with_database_path(
                database_dir.clone(),
                database_dir.join("simple_database_demo.sqlite"),
            )?;
            let handle = app.handle().clone();
            state.database.subscribe(move |change| {
                let _ = handle.emit("database-change", change);
            });
            app.manage(Mutex::new(state));
            app.manage(Mutex::new(DebugMetricsState::new()));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            datasets,
            ensure_dataset,
            sync_github_repo,
            groups,
            rows,
            cache_stats,
            debug_metrics,
            set_cache_config,
            add_sample_item,
            reseed_dataset
        ])
        .run(tauri::generate_context!())
        .expect("failed to run SimpleDatabase demo");
}

fn contacts_table() -> TableConfig {
    TableConfig::new("contacts", "id")
        .column(
            ColumnDef::new("id", "INTEGER")
                .primary_key()
                .auto_increment(),
        )
        .column(ColumnDef::new("first_name", "TEXT").not_null())
        .column(ColumnDef::new("last_name", "TEXT").not_null())
        .column(ColumnDef::new("display_name", "TEXT").not_null())
        .column(ColumnDef::new("email", "TEXT").not_null())
        .column(ColumnDef::new("phone_number", "TEXT").not_null())
        .column(ColumnDef::new("index_character", "TEXT").not_null())
        .group_by(ColumnSort::asc("index_character"))
        .order_by(ColumnSort::asc("last_name"))
        .index(IndexSpec::new(
            "idx_contacts_group_order",
            vec![
                ColumnSort::asc("index_character"),
                ColumnSort::asc("last_name"),
            ],
        ))
}

fn million_contacts_table() -> TableConfig {
    TableConfig::new("million_contacts", "id")
        .column(
            ColumnDef::new("id", "INTEGER")
                .primary_key()
                .auto_increment(),
        )
        .column(ColumnDef::new("first_name", "TEXT").not_null())
        .column(ColumnDef::new("last_name", "TEXT").not_null())
        .column(ColumnDef::new("display_name", "TEXT").not_null())
        .column(ColumnDef::new("email", "TEXT").not_null())
        .column(ColumnDef::new("phone_number", "TEXT").not_null())
        .column(ColumnDef::new("index_character", "TEXT").not_null())
        .group_by(ColumnSort::asc("index_character"))
        .order_by(ColumnSort::asc("last_name"))
        .index(IndexSpec::new(
            "idx_million_contacts_group_order",
            vec![
                ColumnSort::asc("index_character"),
                ColumnSort::asc("last_name"),
            ],
        ))
}

fn songs_table() -> TableConfig {
    TableConfig::new("songs", "id")
        .column(ColumnDef::new("id", "TEXT").primary_key())
        .column(ColumnDef::new("title", "TEXT").not_null())
        .column(ColumnDef::new("title_norm", "TEXT").not_null())
        .column(ColumnDef::new("artist", "TEXT").not_null())
        .column(ColumnDef::new("index_character", "TEXT").not_null())
        .group_by(ColumnSort::asc("index_character"))
        .order_by(ColumnSort::asc("title_norm"))
        .index(IndexSpec::new(
            "idx_songs_group_order",
            vec![
                ColumnSort::asc("index_character"),
                ColumnSort::asc("title_norm"),
            ],
        ))
}

fn seed_large_contacts(
    database_path: &PathBuf,
    table_name: &str,
    count: usize,
) -> anyhow::Result<()> {
    let mut connection = RawConnection::open(database_path)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -200000;",
    )?;
    let transaction = connection.transaction()?;
    let table_name = quote_identifier(table_name);
    transaction.execute_batch(&format!(
        r#"
WITH digits(d) AS (
  VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)
),
numbers(i) AS (
  SELECT ones.d
       + tens.d * 10
       + hundreds.d * 100
       + thousands.d * 1000
       + ten_thousands.d * 10000
       + hundred_thousands.d * 100000
  FROM digits ones
  CROSS JOIN digits tens
  CROSS JOIN digits hundreds
  CROSS JOIN digits thousands
  CROSS JOIN digits ten_thousands
  CROSS JOIN digits hundred_thousands
)
INSERT INTO {table_name} (
  first_name,
  last_name,
  display_name,
  email,
  phone_number,
  index_character
)
SELECT
  'Person ' || printf('%06d', i),
  substr('ABCDEFGHIJKLMNOPQRSTUVWXYZ', (i % 26) + 1, 1) || ' Group ' || printf('%06d', i / 26),
  substr('ABCDEFGHIJKLMNOPQRSTUVWXYZ', (i % 26) + 1, 1) || ' Group ' || printf('%06d', i / 26) || ', Person ' || printf('%06d', i),
  'person' || printf('%06d', i) || '@million.example',
  '555-' || printf('%03d', (i / 10000) % 1000) || '-' || printf('%04d', i % 10000),
  substr('ABCDEFGHIJKLMNOPQRSTUVWXYZ', (i % 26) + 1, 1)
FROM numbers
WHERE i < {count};
"#
    ))?;
    transaction.commit()?;
    connection.execute_batch("PRAGMA optimize;")?;
    Ok(())
}

fn sample_contacts() -> Vec<BTreeMap<String, BindValue>> {
    let first_names = [
        "Ada",
        "Grace",
        "Katherine",
        "Annie",
        "Margaret",
        "Dorothy",
        "Mary",
        "Radia",
        "Evelyn",
        "Frances",
    ];
    let last_names = [
        "Lovelace",
        "Hopper",
        "Johnson",
        "Easley",
        "Hamilton",
        "Vaughan",
        "Jackson",
        "Perlman",
        "Boyd",
        "Allen",
        "Clarke",
        "Dijkstra",
        "Engelbart",
        "Floyd",
        "Goldberg",
        "Iverson",
        "Kay",
        "Lamport",
        "Minsky",
        "Naur",
        "Papert",
        "Ritchie",
        "Shannon",
        "Turing",
        "Wilkes",
        "Zuse",
    ];
    let mut rows = Vec::new();
    for index in 0..520 {
        let first = first_names[index % first_names.len()];
        let last = last_names[index % last_names.len()];
        rows.push(contact_row(
            first,
            &format!("{last} {index:03}"),
            &format!("555-01{:03}", index % 1_000),
        ));
    }
    rows
}

fn sample_songs() -> Vec<BTreeMap<String, BindValue>> {
    let titles = [
        "Afterglow",
        "Binary Stars",
        "Cascade",
        "Delta Wave",
        "Evergreen",
        "First Light",
        "Golden Hour",
        "Helios",
        "Indigo",
        "Juniper",
        "Kinetic",
        "Low Tide",
        "Moonrise",
        "Northbound",
        "Orbit",
        "Paper Lantern",
        "Quiet Signal",
        "River Run",
        "Signal Fire",
        "Twilight",
        "Ultraviolet",
        "Vector",
        "Wildflower",
        "Zenith",
    ];
    let artists = [
        "The Indexers",
        "SQLite Quartet",
        "Rust Belt",
        "Borrow Checker Trio",
        "The Smooth Scrollers",
    ];
    let mut rows = Vec::new();
    for index in 0..720 {
        let title = format!(
            "{} {}",
            titles[index % titles.len()],
            index / titles.len() + 1
        );
        rows.push(song_row(
            &format!("song-{index:04}"),
            &title,
            artists[index % artists.len()],
        ));
    }
    rows
}

fn generated_contact(index: usize) -> BTreeMap<String, BindValue> {
    let last = format!("Inserted {index:03}");
    contact_row("New", &last, &format!("555-99{:03}", index % 1_000))
}

fn generated_song(index: usize) -> BTreeMap<String, BindValue> {
    let title = format!("Inserted Track {index:03}");
    song_row(
        &format!("inserted-song-{index:04}"),
        &title,
        "Live Update Ensemble",
    )
}

fn contact_row(
    first_name: &str,
    last_name: &str,
    phone_number: &str,
) -> BTreeMap<String, BindValue> {
    let display_name = format!("{last_name}, {first_name}");
    let index_character = last_name.chars().next().unwrap_or('#').to_string();
    BTreeMap::from([
        ("first_name".to_string(), first_name.into()),
        ("last_name".to_string(), last_name.into()),
        ("display_name".to_string(), display_name.into()),
        (
            "email".to_string(),
            format!(
                "{}.{}@example.com",
                first_name.to_lowercase(),
                last_name
                    .split_whitespace()
                    .next()
                    .unwrap_or(last_name)
                    .to_lowercase()
            )
            .into(),
        ),
        ("phone_number".to_string(), phone_number.into()),
        ("index_character".to_string(), index_character.into()),
    ])
}

fn song_row(id: &str, title: &str, artist: &str) -> BTreeMap<String, BindValue> {
    let index_character = title.chars().next().unwrap_or('#').to_string();
    BTreeMap::from([
        ("id".to_string(), id.into()),
        ("title".to_string(), title.into()),
        ("title_norm".to_string(), title.to_lowercase().into()),
        ("artist".to_string(), artist.into()),
        ("index_character".to_string(), index_character.into()),
    ])
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn search_group_info(search: Option<&str>, fields: &[&str]) -> Option<GroupInfo> {
    let search = normalized_search(search)?;
    let mut group_info = GroupInfo::new().with_param("search", format!("%{search}%"));
    let filters = fields
        .iter()
        .map(|field| format!("{field} LIKE @search"))
        .collect::<Vec<_>>()
        .join(" OR ");
    group_info.add_filter(format!("({filters})"));
    Some(group_info)
}

fn normalized_search(search: Option<&str>) -> Option<String> {
    let value = search?.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        sync::{Arc, Mutex},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn temp_database_path(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "simple_database_demo_{name}_{}_{}.sqlite",
            std::process::id(),
            unique
        ))
    }

    fn remove_database_files(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
        let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    }

    #[test]
    fn app_icon_is_valid_rgba_png() {
        let bytes = include_bytes!("../icons/icon.png");
        let decoder = png::Decoder::new(Cursor::new(bytes));
        let mut reader = decoder.read_info().expect("icon should decode");
        let mut buffer = vec![0; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut buffer)
            .expect("icon should have a frame");

        assert_eq!(info.width, 32);
        assert_eq!(info.height, 32);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.buffer_size(), 32 * 32 * 4);
    }

    #[test]
    fn debug_metrics_snapshot_reports_process_usage() {
        let mut metrics = DebugMetricsState::new();
        let snapshot = metrics
            .snapshot()
            .expect("debug metrics should be available for the current process");

        assert!(snapshot.process_memory_bytes > 0);
        assert!(snapshot.total_memory_bytes > 0);
        assert!(snapshot.cpu_count > 0);
    }

    #[test]
    fn demo_state_seeds_grouped_data() {
        let path = temp_database_path("seed");
        remove_database_files(&path);

        {
            let state = DemoState::with_database_path(std::env::temp_dir(), path.clone())
                .expect("state should initialize");
            assert_eq!(
                state.database.object_count(&state.contacts, None).unwrap(),
                520
            );
            assert_eq!(
                state
                    .database
                    .object_count(&state.million_contacts, None)
                    .unwrap(),
                0
            );
            assert_eq!(
                state.database.object_count(&state.songs, None).unwrap(),
                720
            );
            assert!(
                !state
                    .database
                    .groups(&state.contacts, None)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                !state
                    .database
                    .groups(&state.songs, None)
                    .unwrap()
                    .is_empty()
            );
        }

        remove_database_files(&path);
    }

    #[test]
    fn large_dataset_seed_helper_creates_grouped_rows() {
        let path = temp_database_path("large");
        remove_database_files(&path);

        {
            let state = DemoState::with_database_path(std::env::temp_dir(), path.clone())
                .expect("state should initialize");
            seed_large_contacts(&path, &state.million_contacts.name, 10_000)
                .expect("large seed should succeed");
            state.database.clear_memory();

            assert_eq!(
                state
                    .database
                    .object_count(&state.million_contacts, None)
                    .unwrap(),
                10_000
            );
            let groups = state
                .database
                .groups(&state.million_contacts, None)
                .expect("groups should load");
            assert_eq!(groups.len(), 26);
            assert!(groups.iter().all(|group| group.row_count > 0));
        }

        remove_database_files(&path);
    }

    #[test]
    #[ignore = "generates the full 1,000,000 row demo database"]
    fn million_dataset_seed_creates_exact_count() {
        let path = temp_database_path("million");
        remove_database_files(&path);

        {
            let state = DemoState::with_database_path(std::env::temp_dir(), path.clone())
                .expect("state should initialize");
            let count = state
                .ensure_million_contacts()
                .expect("million row seed should succeed");

            assert_eq!(count, MILLION_CONTACTS_COUNT);
            assert_eq!(
                state
                    .database
                    .object_count(&state.million_contacts, None)
                    .unwrap(),
                MILLION_CONTACTS_COUNT
            );
            assert_eq!(
                state
                    .database
                    .groups(&state.million_contacts, None)
                    .unwrap()
                    .len(),
                26
            );
        }

        remove_database_files(&path);
    }

    #[test]
    fn generated_inserts_emit_diff_notifications() {
        let path = temp_database_path("changes");
        remove_database_files(&path);

        {
            let state = DemoState::with_database_path(std::env::temp_dir(), path.clone())
                .expect("state should initialize");
            let changes = Arc::new(Mutex::new(Vec::<ChangeSet>::new()));
            let sink = Arc::clone(&changes);
            state
                .database
                .subscribe(move |change| sink.lock().unwrap().push(change));

            let count = state.database.object_count(&state.contacts, None).unwrap();
            let change = state
                .database
                .insert(&state.contacts, generated_contact(count + 1))
                .unwrap();

            assert_eq!(change.kind, simple_database::ChangeKind::Insert);
            assert!(change.rows[0].after.is_some());
            assert!(change.requires_refresh);
            assert!(
                changes
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|change| change.kind == simple_database::ChangeKind::Insert)
            );
        }

        remove_database_files(&path);
    }

    #[test]
    fn github_context_splits_screens_and_searches_local_db() {
        let app_data = temp_database_path("github_app_data");
        let path = temp_database_path("github_main");
        remove_database_files(&path);

        {
            let mut state =
                DemoState::with_database_path(app_data.clone(), path.clone()).expect("state");
            let github_db =
                SimpleDatabase::from_connection(RawConnection::open_in_memory().unwrap()).unwrap();
            let items = github::github_items_table();
            github_db.create_table(&items).unwrap();
            github_db
                .insert(
                    &items,
                    BTreeMap::from([
                        ("id".to_string(), "issue:1".into()),
                        ("kind".to_string(), "issue".into()),
                        ("number".to_string(), 1.into()),
                        ("title".to_string(), "Bug in renderer".into()),
                        ("state".to_string(), "open".into()),
                        ("author".to_string(), "octocat".into()),
                        ("comments".to_string(), 2.into()),
                        ("created_at".to_string(), "2026-01-01".into()),
                        ("updated_at".to_string(), "2026-01-03".into()),
                        ("closed_at".to_string(), BindValue::Null),
                        ("url".to_string(), "https://github.com/o/r/issues/1".into()),
                        ("group_key".to_string(), "Issues · open".into()),
                        ("sort_key".to_string(), "2026-01-03".into()),
                        ("raw_json".to_string(), "{}".into()),
                    ]),
                )
                .unwrap();
            github_db
                .insert(
                    &items,
                    BTreeMap::from([
                        ("id".to_string(), "pull_request:2".into()),
                        ("kind".to_string(), "pull_request".into()),
                        ("number".to_string(), 2.into()),
                        ("title".to_string(), "Fix renderer".into()),
                        ("state".to_string(), "closed".into()),
                        ("author".to_string(), "octocat".into()),
                        ("comments".to_string(), 1.into()),
                        ("created_at".to_string(), "2026-01-01".into()),
                        ("updated_at".to_string(), "2026-01-02".into()),
                        ("closed_at".to_string(), "2026-01-02".into()),
                        ("url".to_string(), "https://github.com/o/r/pull/2".into()),
                        ("group_key".to_string(), "Pull requests · closed".into()),
                        ("sort_key".to_string(), "2026-01-02".into()),
                        ("raw_json".to_string(), "{}".into()),
                    ]),
                )
                .unwrap();
            github_db
                .insert(
                    &items,
                    BTreeMap::from([
                        ("id".to_string(), "discussion:3".into()),
                        ("kind".to_string(), "discussion".into()),
                        ("number".to_string(), 3.into()),
                        ("title".to_string(), "Renderer ideas".into()),
                        ("state".to_string(), "General".into()),
                        ("author".to_string(), "octocat".into()),
                        ("comments".to_string(), 4.into()),
                        ("created_at".to_string(), "2026-01-01".into()),
                        ("updated_at".to_string(), "2026-01-04".into()),
                        ("closed_at".to_string(), BindValue::Null),
                        (
                            "url".to_string(),
                            "https://github.com/o/r/discussions/3".into(),
                        ),
                        ("group_key".to_string(), "Discussions · General".into()),
                        ("sort_key".to_string(), "2026-01-04".into()),
                        ("raw_json".to_string(), "{}".into()),
                    ]),
                )
                .unwrap();
            state.github_repo = Some(github::GithubRepoState {
                database: github_db,
                items,
                full_name: "o/r".to_string(),
            });

            let issues = state.dataset_context("github:issues", Some("bug")).unwrap();
            assert_eq!(
                issues
                    .database
                    .object_count(issues.table, issues.group_info.as_ref())
                    .unwrap(),
                1
            );
            let prs = state
                .dataset_context("github:pull_requests", Some("bug"))
                .unwrap();
            assert_eq!(
                prs.database
                    .object_count(prs.table, prs.group_info.as_ref())
                    .unwrap(),
                0
            );
            let discussions = state
                .dataset_context("github:discussions", Some("ideas"))
                .unwrap();
            assert_eq!(
                discussions
                    .database
                    .object_count(discussions.table, discussions.group_info.as_ref())
                    .unwrap(),
                1
            );
        }

        remove_database_files(&path);
    }
}
