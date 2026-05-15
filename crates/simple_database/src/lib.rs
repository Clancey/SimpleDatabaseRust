use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroUsize,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use lru::LruCache;
use rusqlite::{
    Connection, OpenFlags, ToSql, params_from_iter,
    types::{ToSqlOutput, Value as SqlValue, ValueRef},
};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value as JsonValue};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, SimpleDatabaseError>;
pub type RowObject = BTreeMap<String, JsonValue>;
pub type SubscriberId = usize;

#[derive(Debug, Error)]
pub enum SimpleDatabaseError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("named SQL cannot contain positional '?' parameters")]
    PositionalParameterInNamedSql,
    #[error("named parameter {0} was not provided")]
    MissingNamedParameter(String),
    #[error("section {section} is out of range for {section_count} sections")]
    InvalidSection {
        section: usize,
        section_count: usize,
    },
    #[error("row {row} in section {section} was not found")]
    RowNotFound { section: usize, row: usize },
    #[error("table {table} primary key {primary_key} is required")]
    MissingPrimaryKey { table: String, primary_key: String },
    #[error("update for table {0} did not include any non-primary-key columns")]
    NoColumnsToUpdate(String),
    #[error("cache limits must fit in usize")]
    InvalidCacheLimit,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum BindValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    Bool(bool),
}

impl BindValue {
    pub fn from_json(value: &JsonValue) -> BindValue {
        match value {
            JsonValue::Null => BindValue::Null,
            JsonValue::Bool(value) => BindValue::Bool(*value),
            JsonValue::Number(value) => {
                if let Some(value) = value.as_i64() {
                    BindValue::Integer(value)
                } else if let Some(value) = value.as_u64() {
                    BindValue::Integer(value.min(i64::MAX as u64) as i64)
                } else if let Some(value) = value.as_f64() {
                    BindValue::Real(value)
                } else {
                    BindValue::Null
                }
            }
            JsonValue::String(value) => BindValue::Text(value.clone()),
            JsonValue::Array(_) | JsonValue::Object(_) => BindValue::Text(value.to_string()),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        match self {
            BindValue::Null => JsonValue::Null,
            BindValue::Integer(value) => JsonValue::Number(Number::from(*value)),
            BindValue::Real(value) => Number::from_f64(*value)
                .map(JsonValue::Number)
                .unwrap_or(JsonValue::Null),
            BindValue::Text(value) => JsonValue::String(value.clone()),
            BindValue::Blob(value) => JsonValue::Array(
                value
                    .iter()
                    .map(|byte| JsonValue::Number(Number::from(*byte)))
                    .collect(),
            ),
            BindValue::Bool(value) => JsonValue::Bool(*value),
        }
    }

    fn cache_key(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "null".to_string())
    }
}

impl From<&str> for BindValue {
    fn from(value: &str) -> Self {
        BindValue::Text(value.to_string())
    }
}

impl From<String> for BindValue {
    fn from(value: String) -> Self {
        BindValue::Text(value)
    }
}

impl From<i64> for BindValue {
    fn from(value: i64) -> Self {
        BindValue::Integer(value)
    }
}

impl From<i32> for BindValue {
    fn from(value: i32) -> Self {
        BindValue::Integer(value.into())
    }
}

impl From<usize> for BindValue {
    fn from(value: usize) -> Self {
        BindValue::Integer(value.min(i64::MAX as usize) as i64)
    }
}

impl From<f64> for BindValue {
    fn from(value: f64) -> Self {
        BindValue::Real(value)
    }
}

impl From<bool> for BindValue {
    fn from(value: bool) -> Self {
        BindValue::Bool(value)
    }
}

impl ToSql for BindValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self {
            BindValue::Null => ToSqlOutput::Owned(SqlValue::Null),
            BindValue::Integer(value) => ToSqlOutput::Owned(SqlValue::Integer(*value)),
            BindValue::Real(value) => ToSqlOutput::Owned(SqlValue::Real(*value)),
            BindValue::Text(value) => ToSqlOutput::Owned(SqlValue::Text(value.clone())),
            BindValue::Blob(value) => ToSqlOutput::Owned(SqlValue::Blob(value.clone())),
            BindValue::Bool(value) => ToSqlOutput::Owned(SqlValue::Integer(i64::from(*value))),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    fn sql(&self) -> &'static str {
        match self {
            SortDirection::Asc => "ASC",
            SortDirection::Desc => "DESC",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnSort {
    pub column: String,
    pub direction: SortDirection,
}

impl ColumnSort {
    pub fn asc(column: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            direction: SortDirection::Asc,
        }
    }

    pub fn desc(column: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            direction: SortDirection::Desc,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub sql_type: String,
    pub primary_key: bool,
    pub auto_increment: bool,
    pub not_null: bool,
    pub unique: bool,
}

impl ColumnDef {
    pub fn new(name: impl Into<String>, sql_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            sql_type: sql_type.into(),
            primary_key: false,
            auto_increment: false,
            not_null: false,
            unique: false,
        }
    }

    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self
    }

    pub fn auto_increment(mut self) -> Self {
        self.auto_increment = true;
        self
    }

    pub fn not_null(mut self) -> Self {
        self.not_null = true;
        self
    }

    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexSpec {
    pub name: String,
    pub columns: Vec<ColumnSort>,
    pub unique: bool,
}

impl IndexSpec {
    pub fn new(name: impl Into<String>, columns: Vec<ColumnSort>) -> Self {
        Self {
            name: name.into(),
            columns,
            unique: false,
        }
    }

    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableConfig {
    pub name: String,
    pub primary_key: String,
    pub columns: Vec<ColumnDef>,
    pub group_by: Option<ColumnSort>,
    pub order_by: Option<ColumnSort>,
    pub indexes: Vec<IndexSpec>,
}

impl TableConfig {
    pub fn new(name: impl Into<String>, primary_key: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            primary_key: primary_key.into(),
            columns: Vec::new(),
            group_by: None,
            order_by: None,
            indexes: Vec::new(),
        }
    }

    pub fn column(mut self, column: ColumnDef) -> Self {
        self.columns.push(column);
        self
    }

    pub fn group_by(mut self, sort: ColumnSort) -> Self {
        self.group_by = Some(sort);
        self
    }

    pub fn order_by(mut self, sort: ColumnSort) -> Self {
        self.order_by = Some(sort);
        self
    }

    pub fn index(mut self, index: IndexSpec) -> Self {
        self.indexes.push(index);
        self
    }

    fn generated_indexes(&self) -> Vec<IndexSpec> {
        let mut indexes = self.indexes.clone();
        if let Some(group_by) = &self.group_by {
            indexes.push(IndexSpec::new(
                format!("idx_{}_group_{}", self.name, group_by.column),
                vec![group_by.clone()],
            ));
        }
        if let Some(order_by) = &self.order_by {
            indexes.push(IndexSpec::new(
                format!("idx_{}_order_{}", self.name, order_by.column),
                vec![order_by.clone()],
            ));
        }
        indexes
    }
}

pub trait TableSpec {
    fn table_config() -> TableConfig;
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GroupInfo {
    pub group_by: Option<String>,
    pub group_desc: bool,
    pub order_by: Option<String>,
    pub order_desc: bool,
    pub filter: Option<String>,
    pub from: Option<String>,
    pub limit: Option<usize>,
    pub params: BTreeMap<String, BindValue>,
    pub use_table_defaults: bool,
}

impl Default for GroupInfo {
    fn default() -> Self {
        Self {
            group_by: None,
            group_desc: false,
            order_by: None,
            order_desc: false,
            filter: None,
            from: None,
            limit: None,
            params: BTreeMap::new(),
            use_table_defaults: true,
        }
    }
}

impl GroupInfo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ungrouped() -> Self {
        Self {
            use_table_defaults: false,
            ..Self::default()
        }
    }

    pub fn add_filter(&mut self, filter: impl AsRef<str>) {
        let filter = filter.as_ref();
        self.filter = Some(match self.filter.take() {
            Some(existing) if !existing.trim().is_empty() => format!("{existing} AND {filter}"),
            _ => filter.to_string(),
        });
    }

    pub fn with_param(mut self, name: impl Into<String>, value: impl Into<BindValue>) -> Self {
        self.params.insert(normalize_param_name(name), value.into());
        self
    }

    pub fn set_param(&mut self, name: impl Into<String>, value: impl Into<BindValue>) {
        self.params.insert(normalize_param_name(name), value.into());
    }

    fn effective(table: &TableConfig, requested: Option<&GroupInfo>) -> Self {
        let mut info = requested.cloned().unwrap_or_default();
        if info.use_table_defaults {
            if info.group_by.is_none() {
                if let Some(group_by) = &table.group_by {
                    info.group_by = Some(group_by.column.clone());
                    info.group_desc = group_by.direction == SortDirection::Desc;
                }
            }
            if info.order_by.is_none() {
                if let Some(order_by) = &table.order_by {
                    info.order_by = Some(order_by.column.clone());
                    info.order_desc = order_by.direction == SortDirection::Desc;
                }
            }
        }
        info
    }

    fn cache_key(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| format!("{self:?}"))
    }

    fn source_sql(&self, table: &TableConfig) -> String {
        match self
            .from
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(from) => format!("{} {from}", quote_identifier(&table.name)),
            None => quote_identifier(&table.name),
        }
    }

    fn filter_sql(&self, include_where: bool) -> String {
        match self
            .filter
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(filter) if include_where => format!(" WHERE {filter}"),
            Some(filter) => format!(" AND {filter}"),
            None => String::new(),
        }
    }

    fn order_sql(&self) -> String {
        let mut parts = Vec::new();
        if let Some(group_by) = self.group_by.as_deref().filter(|value| !value.is_empty()) {
            parts.push(format!(
                "{group_by} {}",
                if self.group_desc { "DESC" } else { "ASC" }
            ));
        }
        if let Some(order_by) = self.order_by.as_deref().filter(|value| !value.is_empty()) {
            if self.group_by.as_deref() != Some(order_by) {
                parts.push(format!(
                    "{order_by} {}",
                    if self.order_desc { "DESC" } else { "ASC" }
                ));
            }
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {}", parts.join(", "))
        }
    }

    fn limit_sql(&self) -> String {
        self.limit
            .map(|limit| format!(" LIMIT {limit}"))
            .unwrap_or_default()
    }

    fn bind_named(
        &self,
        sql: &str,
        injected_params: Option<&BTreeMap<String, BindValue>>,
    ) -> Result<(String, Vec<BindValue>)> {
        bind_named_sql(sql, &self.params, injected_params)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Group {
    pub group_string: String,
    pub row_count: usize,
    pub order: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheConfig {
    pub row_limit: usize,
    pub object_limit: usize,
    pub group_limit: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            row_limit: 2_000,
            object_limit: 2_000,
            group_limit: 256,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheStats {
    pub row_limit: usize,
    pub object_limit: usize,
    pub group_limit: usize,
    pub rows_cached: usize,
    pub objects_cached: usize,
    pub groups_cached: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Insert,
    InsertOrReplace,
    Update,
    Delete,
    BatchInsert,
    BatchUpdate,
    BatchDelete,
    Refresh,
    CacheInvalidated,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RowLocation {
    pub section: Option<usize>,
    pub row: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RowChange {
    pub table: String,
    pub primary_key: Option<BindValue>,
    pub before: Option<RowObject>,
    pub after: Option<RowObject>,
    pub location: Option<RowLocation>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GroupChange {
    pub group_string: String,
    pub before_count: Option<usize>,
    pub after_count: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChangeSet {
    pub id: u64,
    pub table: String,
    pub kind: ChangeKind,
    pub rows: Vec<RowChange>,
    pub groups: Vec<GroupChange>,
    pub affected: usize,
    pub cache_invalidated: bool,
    pub requires_refresh: bool,
}

struct CacheState {
    config: CacheConfig,
    rows: LruCache<String, RowObject>,
    objects: LruCache<String, RowObject>,
    groups: LruCache<String, Vec<Group>>,
}

impl CacheState {
    fn new(config: CacheConfig) -> Result<Self> {
        Ok(Self {
            rows: LruCache::new(non_zero_limit(config.row_limit)?),
            objects: LruCache::new(non_zero_limit(config.object_limit)?),
            groups: LruCache::new(non_zero_limit(config.group_limit)?),
            config,
        })
    }

    fn stats(&self) -> CacheStats {
        CacheStats {
            row_limit: self.config.row_limit,
            object_limit: self.config.object_limit,
            group_limit: self.config.group_limit,
            rows_cached: self.rows.len(),
            objects_cached: self.objects.len(),
            groups_cached: self.groups.len(),
        }
    }

    fn set_config(&mut self, config: CacheConfig) -> Result<()> {
        self.rows.resize(non_zero_limit(config.row_limit)?);
        self.objects.resize(non_zero_limit(config.object_limit)?);
        self.groups.resize(non_zero_limit(config.group_limit)?);
        self.config = config;
        Ok(())
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.objects.clear();
        self.groups.clear();
    }
}

type Subscriber = Arc<dyn Fn(ChangeSet) + Send + Sync + 'static>;

pub struct SimpleDatabase {
    connection: Mutex<Connection>,
    cache: Mutex<CacheState>,
    subscribers: Mutex<HashMap<SubscriberId, Subscriber>>,
    next_change_id: AtomicU64,
    next_subscriber_id: AtomicUsize,
}

impl SimpleDatabase {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        Ok(Self::from_connection(connection)?)
    }

    pub fn from_connection(connection: Connection) -> Result<Self> {
        Ok(Self {
            connection: Mutex::new(connection),
            cache: Mutex::new(CacheState::new(CacheConfig::default())?),
            subscribers: Mutex::new(HashMap::new()),
            next_change_id: AtomicU64::new(1),
            next_subscriber_id: AtomicUsize::new(1),
        })
    }

    pub fn subscribe<F>(&self, subscriber: F) -> SubscriberId
    where
        F: Fn(ChangeSet) + Send + Sync + 'static,
    {
        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        self.subscribers
            .lock()
            .expect("subscriber mutex poisoned")
            .insert(id, Arc::new(subscriber));
        id
    }

    pub fn unsubscribe(&self, id: SubscriberId) -> bool {
        self.subscribers
            .lock()
            .expect("subscriber mutex poisoned")
            .remove(&id)
            .is_some()
    }

    pub fn cache_config(&self) -> CacheConfig {
        self.cache
            .lock()
            .expect("cache mutex poisoned")
            .config
            .clone()
    }

    pub fn set_cache_config(&self, config: CacheConfig) -> Result<()> {
        self.cache
            .lock()
            .expect("cache mutex poisoned")
            .set_config(config)?;
        self.emit(ChangeSet {
            id: 0,
            table: "*".to_string(),
            kind: ChangeKind::CacheInvalidated,
            rows: Vec::new(),
            groups: Vec::new(),
            affected: 0,
            cache_invalidated: false,
            requires_refresh: false,
        });
        Ok(())
    }

    pub fn cache_stats(&self) -> CacheStats {
        self.cache.lock().expect("cache mutex poisoned").stats()
    }

    pub fn clear_memory(&self) {
        self.cache.lock().expect("cache mutex poisoned").clear();
        self.emit(ChangeSet {
            id: 0,
            table: "*".to_string(),
            kind: ChangeKind::CacheInvalidated,
            rows: Vec::new(),
            groups: Vec::new(),
            affected: 0,
            cache_invalidated: true,
            requires_refresh: false,
        });
    }

    pub fn create_table(&self, table: &TableConfig) -> Result<()> {
        let connection = self.connection.lock().expect("connection mutex poisoned");
        connection.execute(&create_table_sql(table), [])?;
        for index in table.generated_indexes() {
            connection.execute(&create_index_sql(table, &index), [])?;
        }
        Ok(())
    }

    pub fn execute(&self, sql: &str, params: &[BindValue]) -> Result<usize> {
        let affected = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            connection.execute(sql, params_from_iter(params.iter()))?
        };
        if affected > 0 {
            self.invalidate_all();
            self.emit(ChangeSet {
                id: 0,
                table: "*".to_string(),
                kind: ChangeKind::Refresh,
                rows: Vec::new(),
                groups: Vec::new(),
                affected,
                cache_invalidated: true,
                requires_refresh: true,
            });
        }
        Ok(affected)
    }

    pub fn query(&self, sql: &str, params: &[BindValue]) -> Result<Vec<RowObject>> {
        let connection = self.connection.lock().expect("connection mutex poisoned");
        query_rows_locked(&connection, sql, params)
    }

    pub fn groups(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<Vec<Group>> {
        let info = GroupInfo::effective(table, group_info);
        let cache_key = group_cache_key(table, &info);
        if let Some(groups) = self
            .cache
            .lock()
            .expect("cache mutex poisoned")
            .groups
            .get(&cache_key)
            .cloned()
        {
            return Ok(groups);
        }

        let groups = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            if let Some(group_by) = info.group_by.as_deref().filter(|value| !value.is_empty()) {
                let sql = format!(
                    "SELECT {group_by} AS group_string, COUNT(*) AS row_count FROM {}{} GROUP BY {group_by} ORDER BY {group_by} {}{}",
                    info.source_sql(table),
                    info.filter_sql(true),
                    if info.group_desc { "DESC" } else { "ASC" },
                    info.limit_sql()
                );
                let (sql, bindings) = info.bind_named(&sql, None)?;
                let rows = query_rows_locked(&connection, &sql, &bindings)?;
                rows.into_iter()
                    .enumerate()
                    .map(|(order, row)| {
                        let group_string = row
                            .get("group_string")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let row_count = json_usize(row.get("row_count")).unwrap_or_default();
                        Group {
                            group_string,
                            row_count: limit_count(row_count, info.limit),
                            order,
                        }
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![Group {
                    group_string: String::new(),
                    row_count: self.object_count_locked(&connection, table, &info)?,
                    order: 0,
                }]
            }
        };

        let mut cache = self.cache.lock().expect("cache mutex poisoned");
        if cache.config.group_limit > 0 {
            cache.groups.put(cache_key, groups.clone());
        }
        Ok(groups)
    }

    pub fn make_class_instant(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<Vec<Group>> {
        self.groups(table, group_info)
    }

    pub fn update_instant(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<Vec<Group>> {
        self.invalidate_table(&table.name);
        self.groups(table, group_info)
    }

    pub fn number_of_sections(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<usize> {
        Ok(self.groups(table, group_info)?.len())
    }

    pub fn section_header(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        section: usize,
    ) -> Result<String> {
        let groups = self.groups(table, group_info)?;
        groups
            .get(section)
            .map(|group| group.group_string.clone())
            .ok_or(SimpleDatabaseError::InvalidSection {
                section,
                section_count: groups.len(),
            })
    }

    pub fn quick_jump(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<Vec<String>> {
        Ok(self
            .groups(table, group_info)?
            .iter()
            .map(|group| {
                group
                    .group_string
                    .chars()
                    .next()
                    .map(|value| value.to_string())
                    .unwrap_or_default()
            })
            .collect())
    }

    pub fn rows_in_section(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        section: usize,
    ) -> Result<usize> {
        let groups = self.groups(table, group_info)?;
        groups.get(section).map(|group| group.row_count).ok_or(
            SimpleDatabaseError::InvalidSection {
                section,
                section_count: groups.len(),
            },
        )
    }

    pub fn object_for_row(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        section: usize,
        row: usize,
    ) -> Result<RowObject> {
        self.row_window(table, group_info, section, row, 1)?
            .into_iter()
            .next()
            .ok_or(SimpleDatabaseError::RowNotFound { section, row })
    }

    pub fn row_window(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        section: usize,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<RowObject>> {
        let info = GroupInfo::effective(table, group_info);
        let groups = self.groups(table, Some(&info))?;
        let group = groups
            .get(section)
            .ok_or(SimpleDatabaseError::InvalidSection {
                section,
                section_count: groups.len(),
            })?
            .clone();
        if limit == 0 || offset >= group.row_count {
            return Ok(Vec::new());
        }

        let mut cached_rows = Vec::new();
        let mut all_cached = true;
        {
            let mut cache = self.cache.lock().expect("cache mutex poisoned");
            for row_index in offset..offset + limit.min(group.row_count - offset) {
                let row_key = row_cache_key(table, &info, section, row_index);
                if let Some(row) = cache.rows.get(&row_key) {
                    cached_rows.push(row.clone());
                } else {
                    all_cached = false;
                    break;
                }
            }
        }
        if all_cached {
            return Ok(cached_rows);
        }

        let mut injected = BTreeMap::new();
        injected.insert(
            "@GroupByParam".to_string(),
            BindValue::Text(group.group_string),
        );
        injected.insert("@OffsetParam".to_string(), BindValue::from(offset));
        injected.insert("@TakeParam".to_string(), BindValue::from(limit));

        let group_filter = match info.group_by.as_deref().filter(|value| !value.is_empty()) {
            Some(group_by) => format!(
                " WHERE {group_by} = @GroupByParam{}",
                info.filter_sql(false)
            ),
            None => info.filter_sql(true),
        };
        let sql = format!(
            "SELECT * FROM {}{}{} LIMIT @TakeParam OFFSET @OffsetParam",
            info.source_sql(table),
            group_filter,
            info.order_sql()
        );
        let (sql, bindings) = info.bind_named(&sql, Some(&injected))?;
        let rows = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            query_rows_locked(&connection, &sql, &bindings)?
        };

        let mut cache = self.cache.lock().expect("cache mutex poisoned");
        for (index, row) in rows.iter().enumerate() {
            if cache.config.row_limit > 0 {
                cache.rows.put(
                    row_cache_key(table, &info, section, offset + index),
                    row.clone(),
                );
            }
            cache_object_if_possible(&mut cache, table, row);
        }
        Ok(rows)
    }

    pub fn get_object(
        &self,
        table: &TableConfig,
        primary_key: impl Into<BindValue>,
    ) -> Result<Option<RowObject>> {
        let primary_key = primary_key.into();
        let cache_key = object_cache_key(table, &primary_key);
        if let Some(row) = self
            .cache
            .lock()
            .expect("cache mutex poisoned")
            .objects
            .get(&cache_key)
            .cloned()
        {
            return Ok(Some(row));
        }

        let row = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            query_object_by_pk_locked(&connection, table, &primary_key)?
        };
        if let Some(row) = &row {
            let mut cache = self.cache.lock().expect("cache mutex poisoned");
            cache_object_if_possible(&mut cache, table, row);
        }
        Ok(row)
    }

    pub fn object_by_index(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        index: usize,
    ) -> Result<Option<RowObject>> {
        Ok(self
            .flat_row_window(table, group_info, index, 1)?
            .into_iter()
            .next())
    }

    pub fn flat_row_window(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<RowObject>> {
        let info = GroupInfo::effective(table, group_info);
        let mut injected = BTreeMap::new();
        injected.insert("@OffsetParam".to_string(), BindValue::from(offset));
        injected.insert("@TakeParam".to_string(), BindValue::from(limit));
        let sql = format!(
            "SELECT * FROM {}{}{} LIMIT @TakeParam OFFSET @OffsetParam",
            info.source_sql(table),
            info.filter_sql(true),
            info.order_sql()
        );
        let (sql, bindings) = info.bind_named(&sql, Some(&injected))?;
        let rows = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            query_rows_locked(&connection, &sql, &bindings)?
        };
        let mut cache = self.cache.lock().expect("cache mutex poisoned");
        for row in &rows {
            cache_object_if_possible(&mut cache, table, row);
        }
        Ok(rows)
    }

    pub fn object_count(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<usize> {
        let info = GroupInfo::effective(table, group_info);
        let connection = self.connection.lock().expect("connection mutex poisoned");
        self.object_count_locked(&connection, table, &info)
    }

    pub fn distinct_object_count(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        column: &str,
    ) -> Result<usize> {
        let info = GroupInfo::effective(table, group_info);
        let sql = format!(
            "SELECT COUNT(DISTINCT {column}) FROM {}{}{}",
            info.source_sql(table),
            info.filter_sql(true),
            info.limit_sql()
        );
        let (sql, bindings) = info.bind_named(&sql, None)?;
        let count = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            query_usize_locked(&connection, &sql, &bindings)?
        };
        Ok(limit_count(count, info.limit))
    }

    pub fn get_objects(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
    ) -> Result<Vec<RowObject>> {
        let info = GroupInfo::effective(table, group_info);
        let sql = format!(
            "SELECT * FROM {}{}{}{}",
            info.source_sql(table),
            info.filter_sql(true),
            info.order_sql(),
            info.limit_sql()
        );
        let (sql, bindings) = info.bind_named(&sql, None)?;
        let rows = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            query_rows_locked(&connection, &sql, &bindings)?
        };
        let mut cache = self.cache.lock().expect("cache mutex poisoned");
        for row in &rows {
            cache_object_if_possible(&mut cache, table, row);
        }
        Ok(rows)
    }

    pub fn prefetch_section(
        &self,
        table: &TableConfig,
        group_info: Option<&GroupInfo>,
        section: usize,
        offset: usize,
        limit: usize,
    ) -> Result<usize> {
        Ok(self
            .row_window(table, group_info, section, offset, limit)?
            .len())
    }

    pub fn insert(
        &self,
        table: &TableConfig,
        values: BTreeMap<String, BindValue>,
    ) -> Result<ChangeSet> {
        self.write_insert(table, values, ChangeKind::Insert, false)
    }

    pub fn insert_or_replace(
        &self,
        table: &TableConfig,
        values: BTreeMap<String, BindValue>,
    ) -> Result<ChangeSet> {
        self.write_insert(table, values, ChangeKind::InsertOrReplace, true)
    }

    pub fn insert_all(
        &self,
        table: &TableConfig,
        rows: Vec<BTreeMap<String, BindValue>>,
    ) -> Result<ChangeSet> {
        let mut row_changes = Vec::new();
        let affected = {
            let mut connection = self.connection.lock().expect("connection mutex poisoned");
            let transaction = connection.transaction()?;
            let mut affected = 0;
            for values in rows {
                let primary_key = values.get(&table.primary_key).cloned();
                affected += execute_insert_locked(&transaction, table, &values, false)?;
                let primary_key = primary_key
                    .or_else(|| Some(BindValue::Integer(transaction.last_insert_rowid())));
                let after = primary_key.as_ref().and_then(|primary_key| {
                    query_object_by_pk_locked(&transaction, table, primary_key)
                        .ok()
                        .flatten()
                });
                row_changes.push(RowChange {
                    table: table.name.clone(),
                    primary_key,
                    before: None,
                    after,
                    location: None,
                });
            }
            transaction.commit()?;
            affected
        };
        self.invalidate_table(&table.name);
        let change = ChangeSet {
            id: 0,
            table: table.name.clone(),
            kind: ChangeKind::BatchInsert,
            rows: row_changes,
            groups: Vec::new(),
            affected,
            cache_invalidated: true,
            requires_refresh: true,
        };
        self.emit(change.clone());
        Ok(change)
    }

    pub fn update(
        &self,
        table: &TableConfig,
        values: BTreeMap<String, BindValue>,
    ) -> Result<ChangeSet> {
        let primary_key = values.get(&table.primary_key).cloned().ok_or_else(|| {
            SimpleDatabaseError::MissingPrimaryKey {
                table: table.name.clone(),
                primary_key: table.primary_key.clone(),
            }
        })?;
        let (before, after, affected) = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            let before = query_object_by_pk_locked(&connection, table, &primary_key)?;
            let set_columns = values
                .keys()
                .filter(|column| *column != &table.primary_key)
                .cloned()
                .collect::<Vec<_>>();
            if set_columns.is_empty() {
                return Err(SimpleDatabaseError::NoColumnsToUpdate(table.name.clone()));
            }
            let assignments = set_columns
                .iter()
                .map(|column| format!("{} = ?", quote_identifier(column)))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "UPDATE {} SET {assignments} WHERE {} = ?",
                quote_identifier(&table.name),
                quote_identifier(&table.primary_key)
            );
            let mut bindings = set_columns
                .iter()
                .filter_map(|column| values.get(column).cloned())
                .collect::<Vec<_>>();
            bindings.push(primary_key.clone());
            let affected = connection.execute(&sql, params_from_iter(bindings.iter()))?;
            let after = query_object_by_pk_locked(&connection, table, &primary_key)?;
            (before, after, affected)
        };
        self.invalidate_table(&table.name);
        let change = ChangeSet {
            id: 0,
            table: table.name.clone(),
            kind: ChangeKind::Update,
            rows: vec![RowChange {
                table: table.name.clone(),
                primary_key: Some(primary_key),
                before,
                after,
                location: None,
            }],
            groups: Vec::new(),
            affected,
            cache_invalidated: true,
            requires_refresh: true,
        };
        self.emit(change.clone());
        Ok(change)
    }

    pub fn delete(
        &self,
        table: &TableConfig,
        primary_key: impl Into<BindValue>,
    ) -> Result<ChangeSet> {
        let primary_key = primary_key.into();
        let (before, affected) = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            let before = query_object_by_pk_locked(&connection, table, &primary_key)?;
            let sql = format!(
                "DELETE FROM {} WHERE {} = ?",
                quote_identifier(&table.name),
                quote_identifier(&table.primary_key)
            );
            let affected = connection.execute(&sql, params_from_iter([&primary_key]))?;
            (before, affected)
        };
        self.invalidate_table(&table.name);
        let change = ChangeSet {
            id: 0,
            table: table.name.clone(),
            kind: ChangeKind::Delete,
            rows: vec![RowChange {
                table: table.name.clone(),
                primary_key: Some(primary_key),
                before,
                after: None,
                location: None,
            }],
            groups: Vec::new(),
            affected,
            cache_invalidated: true,
            requires_refresh: true,
        };
        self.emit(change.clone());
        Ok(change)
    }

    fn write_insert(
        &self,
        table: &TableConfig,
        values: BTreeMap<String, BindValue>,
        kind: ChangeKind,
        replace: bool,
    ) -> Result<ChangeSet> {
        let primary_key = values.get(&table.primary_key).cloned();
        let (before, primary_key, after, affected) = {
            let connection = self.connection.lock().expect("connection mutex poisoned");
            let before = primary_key
                .as_ref()
                .map(|primary_key| query_object_by_pk_locked(&connection, table, primary_key))
                .transpose()?
                .flatten();
            let affected = execute_insert_locked(&connection, table, &values, replace)?;
            let primary_key =
                primary_key.or_else(|| Some(BindValue::Integer(connection.last_insert_rowid())));
            let after = primary_key
                .as_ref()
                .map(|primary_key| query_object_by_pk_locked(&connection, table, primary_key))
                .transpose()?
                .flatten();
            (before, primary_key, after, affected)
        };
        self.invalidate_table(&table.name);
        let change = ChangeSet {
            id: 0,
            table: table.name.clone(),
            kind,
            rows: vec![RowChange {
                table: table.name.clone(),
                primary_key,
                before,
                after,
                location: None,
            }],
            groups: Vec::new(),
            affected,
            cache_invalidated: true,
            requires_refresh: true,
        };
        self.emit(change.clone());
        Ok(change)
    }

    fn object_count_locked(
        &self,
        connection: &Connection,
        table: &TableConfig,
        info: &GroupInfo,
    ) -> Result<usize> {
        let sql = format!(
            "SELECT COUNT(*) FROM {}{}",
            info.source_sql(table),
            info.filter_sql(true)
        );
        let (sql, bindings) = info.bind_named(&sql, None)?;
        Ok(limit_count(
            query_usize_locked(connection, &sql, &bindings)?,
            info.limit,
        ))
    }

    fn invalidate_table(&self, _table_name: &str) {
        self.cache.lock().expect("cache mutex poisoned").clear();
    }

    fn invalidate_all(&self) {
        self.cache.lock().expect("cache mutex poisoned").clear();
    }

    fn emit(&self, mut change: ChangeSet) {
        change.id = self.next_change_id.fetch_add(1, Ordering::Relaxed);
        let subscribers = self
            .subscribers
            .lock()
            .expect("subscriber mutex poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for subscriber in subscribers {
            subscriber(change.clone());
        }
    }
}

fn non_zero_limit(limit: usize) -> Result<NonZeroUsize> {
    NonZeroUsize::new(limit.max(1)).ok_or(SimpleDatabaseError::InvalidCacheLimit)
}

fn limit_count(count: usize, limit: Option<usize>) -> usize {
    limit.map(|limit| count.min(limit)).unwrap_or(count)
}

fn normalize_param_name(name: impl Into<String>) -> String {
    let name = name.into();
    if name.starts_with('@') {
        name
    } else {
        format!("@{name}")
    }
}

fn bind_named_sql(
    sql: &str,
    params: &BTreeMap<String, BindValue>,
    injected_params: Option<&BTreeMap<String, BindValue>>,
) -> Result<(String, Vec<BindValue>)> {
    if sql.contains('?') {
        return Err(SimpleDatabaseError::PositionalParameterInNamedSql);
    }
    let mut output = String::with_capacity(sql.len());
    let mut bindings = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '@' {
            output.push(ch);
            continue;
        }

        let mut name = String::from("@");
        while let Some(next) = chars.peek().copied() {
            if next.is_ascii_alphanumeric() || next == '_' {
                name.push(next);
                chars.next();
            } else {
                break;
            }
        }

        if name == "@" {
            output.push('@');
            continue;
        }

        output.push('?');
        let value = params
            .get(&name)
            .or_else(|| injected_params.and_then(|params| params.get(&name)))
            .cloned()
            .ok_or_else(|| SimpleDatabaseError::MissingNamedParameter(name.clone()))?;
        bindings.push(value);
    }
    Ok((output, bindings))
}

fn create_table_sql(table: &TableConfig) -> String {
    let column_sql = table
        .columns
        .iter()
        .map(|column| {
            let mut sql = format!("{} {}", quote_identifier(&column.name), column.sql_type);
            if column.primary_key || column.name == table.primary_key {
                sql.push_str(" PRIMARY KEY");
                if column.auto_increment {
                    sql.push_str(" AUTOINCREMENT");
                }
            }
            if column.not_null {
                sql.push_str(" NOT NULL");
            }
            if column.unique {
                sql.push_str(" UNIQUE");
            }
            sql
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE TABLE IF NOT EXISTS {} ({column_sql})",
        quote_identifier(&table.name)
    )
}

fn create_index_sql(table: &TableConfig, index: &IndexSpec) -> String {
    let columns = index
        .columns
        .iter()
        .map(|column| {
            format!(
                "{} {}",
                quote_identifier(&column.column),
                column.direction.sql()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {} INDEX IF NOT EXISTS {} ON {} ({columns})",
        if index.unique { "UNIQUE" } else { "" },
        quote_identifier(&index.name),
        quote_identifier(&table.name)
    )
}

fn execute_insert_locked(
    connection: &Connection,
    table: &TableConfig,
    values: &BTreeMap<String, BindValue>,
    replace: bool,
) -> Result<usize> {
    let columns = values.keys().cloned().collect::<Vec<_>>();
    let column_sql = columns
        .iter()
        .map(|column| quote_identifier(column))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (0..columns.len())
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT {} INTO {} ({column_sql}) VALUES ({placeholders})",
        if replace { "OR REPLACE" } else { "" },
        quote_identifier(&table.name)
    );
    let bindings = columns
        .iter()
        .filter_map(|column| values.get(column))
        .collect::<Vec<_>>();
    Ok(connection.execute(&sql, params_from_iter(bindings))?)
}

fn query_object_by_pk_locked(
    connection: &Connection,
    table: &TableConfig,
    primary_key: &BindValue,
) -> Result<Option<RowObject>> {
    let sql = format!(
        "SELECT * FROM {} WHERE {} = ? LIMIT 1",
        quote_identifier(&table.name),
        quote_identifier(&table.primary_key)
    );
    let mut rows = query_rows_locked(connection, &sql, std::slice::from_ref(primary_key))?;
    Ok(rows.pop())
}

fn query_usize_locked(connection: &Connection, sql: &str, bindings: &[BindValue]) -> Result<usize> {
    let count = connection.query_row(sql, params_from_iter(bindings.iter()), |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(count.max(0) as usize)
}

fn query_rows_locked(
    connection: &Connection,
    sql: &str,
    bindings: &[BindValue],
) -> Result<Vec<RowObject>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params_from_iter(bindings.iter()), row_to_object)?;
    let mut output = Vec::new();
    for row in rows {
        output.push(row?);
    }
    Ok(output)
}

fn row_to_object(row: &rusqlite::Row<'_>) -> rusqlite::Result<RowObject> {
    let row_ref = row.as_ref();
    let mut object = BTreeMap::new();
    for index in 0..row_ref.column_count() {
        let name = row_ref.column_name(index)?.to_string();
        object.insert(name, value_ref_to_json(row.get_ref(index)?));
    }
    Ok(object)
}

fn value_ref_to_json(value: ValueRef<'_>) -> JsonValue {
    match value {
        ValueRef::Null => JsonValue::Null,
        ValueRef::Integer(value) => JsonValue::Number(Number::from(value)),
        ValueRef::Real(value) => Number::from_f64(value)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        ValueRef::Text(value) => JsonValue::String(String::from_utf8_lossy(value).to_string()),
        ValueRef::Blob(value) => JsonValue::Array(
            value
                .iter()
                .map(|byte| JsonValue::Number(Number::from(*byte)))
                .collect(),
        ),
    }
}

fn json_usize(value: Option<&JsonValue>) -> Option<usize> {
    value
        .and_then(JsonValue::as_u64)
        .map(|value| value.min(usize::MAX as u64) as usize)
}

fn cache_object_if_possible(cache: &mut CacheState, table: &TableConfig, row: &RowObject) {
    if cache.config.object_limit == 0 {
        return;
    }
    if let Some(primary_key) = row.get(&table.primary_key).map(BindValue::from_json) {
        cache
            .objects
            .put(object_cache_key(table, &primary_key), row.clone());
    }
}

fn group_cache_key(table: &TableConfig, info: &GroupInfo) -> String {
    format!("group:{}:{}", table.name, info.cache_key())
}

fn row_cache_key(table: &TableConfig, info: &GroupInfo, section: usize, row: usize) -> String {
    format!("row:{}:{}:{section}:{row}", table.name, info.cache_key())
}

fn object_cache_key(table: &TableConfig, primary_key: &BindValue) -> String {
    format!("object:{}:{}", table.name, primary_key.cache_key())
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn people_table() -> TableConfig {
        TableConfig::new("people", "id")
            .column(
                ColumnDef::new("id", "INTEGER")
                    .primary_key()
                    .auto_increment(),
            )
            .column(ColumnDef::new("first_name", "TEXT").not_null())
            .column(ColumnDef::new("last_name", "TEXT").not_null())
            .column(ColumnDef::new("index_character", "TEXT").not_null())
            .group_by(ColumnSort::asc("index_character"))
            .order_by(ColumnSort::asc("last_name"))
    }

    fn row(values: &[(&str, BindValue)]) -> BTreeMap<String, BindValue> {
        values
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    fn database() -> (SimpleDatabase, TableConfig) {
        let db = SimpleDatabase::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let table = people_table();
        db.create_table(&table).unwrap();
        db.insert(
            &table,
            row(&[
                ("first_name", "Ada".into()),
                ("last_name", "Lovelace".into()),
                ("index_character", "L".into()),
            ]),
        )
        .unwrap();
        db.insert(
            &table,
            row(&[
                ("first_name", "Grace".into()),
                ("last_name", "Hopper".into()),
                ("index_character", "H".into()),
            ]),
        )
        .unwrap();
        db.insert(
            &table,
            row(&[
                ("first_name", "Katherine".into()),
                ("last_name", "Johnson".into()),
                ("index_character", "J".into()),
            ]),
        )
        .unwrap();
        (db, table)
    }

    #[test]
    fn groups_and_rows_are_sql_backed() {
        let (db, table) = database();
        assert_eq!(db.number_of_sections(&table, None).unwrap(), 3);
        assert_eq!(db.quick_jump(&table, None).unwrap(), vec!["H", "J", "L"]);
        assert_eq!(db.rows_in_section(&table, None, 0).unwrap(), 1);

        let row = db.object_for_row(&table, None, 2, 0).unwrap();
        assert_eq!(
            row.get("last_name").and_then(JsonValue::as_str),
            Some("Lovelace")
        );
    }

    #[test]
    fn named_parameters_filter_rows() {
        let (db, table) = database();
        let mut info = GroupInfo::new().with_param("letter", "L");
        info.filter = Some("index_character = @letter".to_string());
        assert_eq!(db.object_count(&table, Some(&info)).unwrap(), 1);
        assert_eq!(db.number_of_sections(&table, Some(&info)).unwrap(), 1);
        assert_eq!(db.section_header(&table, Some(&info), 0).unwrap(), "L");
    }

    #[test]
    fn missing_named_parameter_is_an_error() {
        let (db, table) = database();
        let mut info = GroupInfo::new();
        info.filter = Some("index_character = @letter".to_string());
        let error = db.object_count(&table, Some(&info)).unwrap_err();
        assert!(matches!(
            error,
            SimpleDatabaseError::MissingNamedParameter(_)
        ));
    }

    #[test]
    fn repeated_named_parameters_bind_in_occurrence_order() {
        let (db, table) = database();
        let mut info = GroupInfo::ungrouped().with_param("needle", "Ada");
        info.filter = Some("first_name = @needle OR last_name = @needle".to_string());
        let rows = db.get_objects(&table, Some(&info)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("first_name").and_then(JsonValue::as_str),
            Some("Ada")
        );
    }

    #[test]
    fn ungrouped_query_uses_one_section_with_ordering() {
        let (db, table) = database();
        let mut info = GroupInfo::ungrouped();
        info.order_by = Some("first_name".to_string());
        assert_eq!(db.number_of_sections(&table, Some(&info)).unwrap(), 1);
        assert_eq!(db.rows_in_section(&table, Some(&info), 0).unwrap(), 3);

        let row = db.object_for_row(&table, Some(&info), 0, 0).unwrap();
        assert_eq!(
            row.get("first_name").and_then(JsonValue::as_str),
            Some("Ada")
        );
    }

    #[test]
    fn cache_limit_is_adjustable() {
        let (db, table) = database();
        db.set_cache_config(CacheConfig {
            row_limit: 1,
            object_limit: 1,
            group_limit: 1,
        })
        .unwrap();
        db.object_for_row(&table, None, 0, 0).unwrap();
        db.object_for_row(&table, None, 1, 0).unwrap();
        let stats = db.cache_stats();
        assert_eq!(stats.row_limit, 1);
        assert!(stats.rows_cached <= 1);
        assert!(stats.objects_cached <= 1);
    }

    #[test]
    fn writes_emit_change_notifications() {
        let (db, table) = database();
        let changes = Arc::new(Mutex::new(Vec::<ChangeSet>::new()));
        let sink = Arc::clone(&changes);
        db.subscribe(move |change| sink.lock().unwrap().push(change));

        let inserted = db
            .insert(
                &table,
                row(&[
                    ("first_name", "Annie".into()),
                    ("last_name", "Easley".into()),
                    ("index_character", "E".into()),
                ]),
            )
            .unwrap();

        assert_eq!(inserted.kind, ChangeKind::Insert);
        assert!(inserted.requires_refresh);
        let changes = changes.lock().unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change.kind == ChangeKind::Insert)
        );
    }

    #[test]
    fn update_and_delete_emit_diff_payloads() {
        let (db, table) = database();
        let changes = Arc::new(Mutex::new(Vec::<ChangeSet>::new()));
        let sink = Arc::clone(&changes);
        db.subscribe(move |change| sink.lock().unwrap().push(change));

        let existing_row = db.object_for_row(&table, None, 0, 0).unwrap();
        let id = BindValue::from_json(existing_row.get("id").unwrap());
        let updated = db
            .update(
                &table,
                row(&[
                    ("id", id.clone()),
                    ("first_name", "Amazing".into()),
                    ("last_name", "Hopper".into()),
                    ("index_character", "H".into()),
                ]),
            )
            .unwrap();
        assert_eq!(updated.kind, ChangeKind::Update);
        assert!(updated.rows[0].before.is_some());
        assert!(updated.rows[0].after.is_some());

        let deleted = db.delete(&table, id).unwrap();
        assert_eq!(deleted.kind, ChangeKind::Delete);
        assert!(deleted.rows[0].before.is_some());
        assert!(deleted.rows[0].after.is_none());

        let changes = changes.lock().unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change.kind == ChangeKind::Update)
        );
        assert!(
            changes
                .iter()
                .any(|change| change.kind == ChangeKind::Delete)
        );
    }
}
