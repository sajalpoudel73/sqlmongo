//! Connection state, schema sampling and query execution.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use bson::{doc, Bson, Document};
use futures::TryStreamExt;
use mongodb::options::ClientOptions;
use mongodb::Client;
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::convert::{bson_type, pipeline_text, shape};
use crate::plan::{parse_select, plan, referenced_collections};

#[derive(Clone, Serialize)]
pub struct FieldInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    /// share of sampled documents that contain the field (0..1)
    pub coverage: f64,
}

pub struct Sample {
    pub fields: Vec<FieldInfo>,
    pub sampled: usize,
    at: Instant,
}

pub struct Conn {
    pub client: Client,
    pub db_name: String,
    pub uri: String,
}

#[derive(Default)]
pub struct AppState {
    conn: tokio::sync::RwLock<Option<Arc<Conn>>>,
    cache: Mutex<HashMap<(String, String), Arc<Sample>>>,
    pub default_uri: String,
}

#[derive(Serialize)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    #[serde(rename = "rowCount")]
    pub row_count: usize,
    pub truncated: bool,
    #[serde(rename = "elapsedMs")]
    pub elapsed_ms: u128,
    pub collection: Option<String>,
    pub pipeline: Option<String>,
}

pub struct ApiError {
    pub stage: &'static str,
    pub message: String,
}

impl ApiError {
    fn new(stage: &'static str, e: impl ToString) -> Self {
        ApiError { stage, message: e.to_string() }
    }
}

const SAMPLE_DOCS: i64 = 200;
const CACHE_TTL: Duration = Duration::from_secs(60);

pub fn redact_uri(uri: &str) -> String {
    Regex::new(r"(mongodb(?:\+srv)?://)[^/@\s]+@")
        .unwrap()
        .replace(uri, "$1***@")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::redact_uri;

    #[test]
    fn redacts_username_and_password_from_mongodb_uris() {
        assert_eq!(
            redact_uri("mongodb://user:secret@db.example/test"),
            "mongodb://***@db.example/test"
        );
        assert_eq!(
            redact_uri("mongodb+srv://user@cluster.example/test"),
            "mongodb+srv://***@cluster.example/test"
        );
        assert_eq!(redact_uri("mongodb://localhost:27017"), "mongodb://localhost:27017");
    }
}

fn record(
    prefix: &str,
    d: &Document,
    depth: usize,
    order: &mut Vec<String>,
    types: &mut HashMap<String, HashMap<&'static str, usize>>,
) {
    for (k, v) in d {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        let t = bson_type(v);
        if !types.contains_key(&path) {
            order.push(path.clone());
        }
        *types.entry(path.clone()).or_default().entry(t).or_default() += 1;
        if depth < 2 {
            match v {
                Bson::Document(sub) => record(&path, sub, depth + 1, order, types),
                Bson::Array(a) => {
                    for element in a.iter().take(20) {
                        match element {
                            Bson::Document(sub) => record(&format!("{path}[]"), sub, depth + 1, order, types),
                            Bson::Array(_) => {}
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl AppState {
    pub fn new(default_uri: String) -> Self {
        AppState { default_uri, ..Default::default() }
    }

    pub async fn conn(&self) -> Result<Arc<Conn>, ApiError> {
        self.conn
            .read()
            .await
            .clone()
            .ok_or_else(|| ApiError::new("connect", "Not connected. Enter a MongoDB connection string first."))
    }

    pub async fn connect(&self, uri: &str, db: Option<&str>) -> Result<Arc<Conn>> {
        let mut opts = ClientOptions::parse(uri).await.map_err(|_| anyhow!("Invalid MongoDB connection string"))?;
        opts.server_selection_timeout = Some(Duration::from_secs(6));
        opts.connect_timeout = Some(Duration::from_secs(6));
        opts.app_name = Some("sqlmongo".into());
        let default_db = opts.default_database.clone();
        let client = Client::with_options(opts).map_err(|_| anyhow!("Could not initialize MongoDB client"))?;
        client
            .database("admin")
            .run_command(doc! {"ping": 1})
            .await
            .map_err(|_| anyhow!("Could not connect to MongoDB; verify the URI and network access"))?;
        let mut name = db.filter(|d| !d.trim().is_empty()).map(|d| d.trim().to_string()).or(default_db);
        if name.is_none() {
            if let Ok(dbs) = client.list_database_names().await {
                name = dbs.into_iter().find(|d| !matches!(d.as_str(), "admin" | "local" | "config"));
            }
        }
        let conn = Arc::new(Conn {
            client,
            db_name: name.unwrap_or_else(|| "test".to_string()),
            uri: uri.to_string(),
        });
        *self.conn.write().await = Some(conn.clone());
        self.cache.lock().unwrap().clear();
        Ok(conn)
    }

    pub async fn use_db(&self, db: &str) -> Result<Arc<Conn>, ApiError> {
        let cur = self.conn().await?;
        let conn = Arc::new(Conn { client: cur.client.clone(), db_name: db.to_string(), uri: cur.uri.clone() });
        *self.conn.write().await = Some(conn.clone());
        Ok(conn)
    }

    pub async fn databases(&self) -> Vec<String> {
        match self.conn().await {
            Ok(c) => {
                let mut v = c.client.list_database_names().await.unwrap_or_default();
                v.sort();
                v
            }
            Err(_) => vec![],
        }
    }

    pub async fn collections(&self) -> Result<Vec<(String, String)>, ApiError> {
        let c = self.conn().await?;
        let mut cur = c
            .client
            .database(&c.db_name)
            .list_collections()
            .await
            .map_err(|e| ApiError::new("execute", e))?;
        let mut out = vec![];
        while let Some(spec) = cur.try_next().await.map_err(|e| ApiError::new("execute", e))? {
            if spec.name.starts_with("system.") {
                continue;
            }
            out.push((spec.name, format!("{:?}", spec.collection_type).to_lowercase()));
        }
        out.sort();
        Ok(out)
    }

    pub async fn collection_names(&self) -> Result<Vec<String>, ApiError> {
        let c = self.conn().await?;
        let mut names = c
            .client
            .database(&c.db_name)
            .list_collection_names()
            .await
            .map_err(|e| ApiError::new("execute", e))?;
        names.retain(|name| !name.starts_with("system."));
        names.sort();
        Ok(names)
    }

    pub async fn count(&self, coll: &str) -> Option<u64> {
        let c = self.conn().await.ok()?;
        c.client
            .database(&c.db_name)
            .collection::<Document>(coll)
            .estimated_document_count()
            .await
            .ok()
    }

    pub async fn sample(&self, coll: &str, refresh: bool) -> Result<Arc<Sample>, ApiError> {
        let c = self.conn().await?;
        let key = (c.db_name.clone(), coll.to_string());
        if !refresh {
            if let Some(s) = self.cache.lock().unwrap().get(&key) {
                if s.at.elapsed() < CACHE_TTL {
                    return Ok(s.clone());
                }
            }
        }
        let collection = c.client.database(&c.db_name).collection::<Document>(coll);
        let mut cur = collection
            .find(doc! {})
            .limit(SAMPLE_DOCS)
            .await
            .map_err(|e| ApiError::new("execute", e))?;
        let mut order: Vec<String> = vec![];
        let mut types: HashMap<String, HashMap<&'static str, usize>> = HashMap::new();
        let mut n = 0usize;
        while let Some(d) = cur.try_next().await.map_err(|e| ApiError::new("execute", e))? {
            n += 1;
            record("", &d, 0, &mut order, &mut types);
        }
        let fields = order
            .into_iter()
            .map(|name| {
                let t = &types[&name];
                let mut v: Vec<(&&str, &usize)> = t.iter().collect();
                v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                let total: usize = t.values().sum();
                FieldInfo {
                    ty: v.iter().take(2).map(|x| x.0.to_string()).collect::<Vec<String>>().join("|"),
                    coverage: if n > 0 { total.min(n) as f64 / n as f64 } else { 0.0 },
                    name,
                }
            })
            .collect();
        let s = Arc::new(Sample { fields, sampled: n, at: Instant::now() });
        self.cache.lock().unwrap().insert(key, s.clone());
        Ok(s)
    }

    async fn field_maps(
        &self,
        colls: &[String],
    ) -> Result<(HashMap<String, HashSet<String>>, HashMap<String, Vec<String>>), ApiError> {
        let mut sets = HashMap::new();
        let mut lists = HashMap::new();
        for c in colls {
            let s = self.sample(c, false).await?;
            let names: Vec<String> = s.fields.iter().map(|f| f.name.clone()).collect();
            sets.insert(c.clone(), names.iter().filter(|n| !n.contains('.')).cloned().collect());
            lists.insert(c.clone(), names);
        }
        Ok((sets, lists))
    }

    /// Translate only (no execution).
    pub async fn translate(&self, sql: &str) -> Result<(String, String), ApiError> {
        let c = self.conn().await?;
        let sql = sql.trim().trim_end_matches(';');
        let q = parse_select(sql).map_err(|e| ApiError::new("parse", e))?;
        let colls = referenced_collections(&q, &c.db_name).map_err(|e| ApiError::new("translate", e))?;
        let (sets, _) = self.field_maps(&colls).await?;
        let p = plan(&q, &sets, &c.db_name).map_err(|e| ApiError::new("translate", e))?;
        Ok((p.collection.clone(), pipeline_text(&p.collection, &p.pipeline)))
    }

    pub async fn run_sql(&self, sql: &str, max_rows: usize) -> Result<QueryOutput, ApiError> {
        let started = Instant::now();
        let trimmed = sql.trim().trim_end_matches(';').trim();
        if trimmed.is_empty() {
            return Err(ApiError::new("parse", "Type a SQL query first."));
        }

        if let Some(out) = self.special(trimmed, started).await? {
            return Ok(out);
        }

        let c = self.conn().await?;
        let q = parse_select(trimmed).map_err(|e| ApiError::new("parse", e))?;
        let colls = referenced_collections(&q, &c.db_name).map_err(|e| ApiError::new("translate", e))?;
        let (sets, lists) = self.field_maps(&colls).await?;
        let p = plan(&q, &sets, &c.db_name).map_err(|e| ApiError::new("translate", e))?;

        let db = c.client.database(&c.db_name);
        let coll = db.collection::<Document>(&p.collection);
        let mut pipe = p.pipeline.clone();
        pipe.push(doc! {"$limit": (max_rows as i64) + 1});
        let mut cursor = coll
            .aggregate(pipe)
            .allow_disk_use(true)
            .max_time(Duration::from_secs(120))
            .await
            .map_err(|e| ApiError::new("execute", e))?;
        let mut docs: Vec<Document> = vec![];
        while let Some(d) = cursor.try_next().await.map_err(|e| ApiError::new("execute", e))? {
            docs.push(d);
        }
        if docs.is_empty() {
            if let Some(fb) = &p.empty_row_pipeline {
                let mut cur = coll
                    .aggregate(fb.clone())
                    .await
                    .map_err(|e| ApiError::new("execute", e))?;
                while let Some(d) = cur.try_next().await.map_err(|e| ApiError::new("execute", e))? {
                    docs.push(d);
                }
                if docs.is_empty() {
                    // empty collection: synthesize the row from a $documents stage (MongoDB 5.1+)
                    let mut fb2 = vec![doc! {"$documents": [{"x": 1}]}];
                    fb2.extend(fb.iter().cloned());
                    if let Ok(mut cur) = db.aggregate(fb2).await {
                        while let Ok(Some(d)) = cur.try_next().await {
                            docs.push(d);
                        }
                    }
                }
            }
        }
        let truncated = docs.len() > max_rows;
        docs.truncate(max_rows);
        let table = shape(&p, &docs, &lists);
        Ok(QueryOutput {
            row_count: table.rows.len(),
            columns: table.columns,
            rows: table.rows,
            truncated,
            elapsed_ms: started.elapsed().as_millis(),
            collection: Some(p.collection.clone()),
            pipeline: Some(pipeline_text(&p.collection, &p.pipeline)),
        })
    }

    pub async fn table_page(
        &self,
        collection: &str,
        page: usize,
        page_size: usize,
    ) -> Result<TablePage, ApiError> {
        let c = self.conn().await?;
        let db = c.client.database(&c.db_name);
        let coll = db.collection::<Document>(collection);
        let skip = page
            .checked_mul(page_size)
            .filter(|skip| *skip <= i64::MAX as usize)
            .ok_or_else(|| ApiError::new("parse", "The requested page is too large"))?;
        let total = coll
            .count_documents(doc! {})
            .await
            .map_err(|e| ApiError::new("execute", e))?;
        let mut cursor = coll
            .find(doc! {})
            .sort(doc! {"_id": 1})
            .skip(skip as u64)
            .limit(page_size as i64)
            .await
            .map_err(|e| ApiError::new("execute", e))?;
        let mut documents = Vec::new();
        while let Some(document) = cursor.try_next().await.map_err(|e| ApiError::new("execute", e))? {
            documents.push(document);
        }

        let sample = self.sample(collection, false).await?;
        let mut columns: Vec<String> = sample
            .fields
            .iter()
            .filter(|field| !field.name.contains('.'))
            .map(|field| field.name.clone())
            .collect();
        for document in &documents {
            for key in document.keys() {
                if !columns.contains(key) {
                    columns.push(key.clone());
                }
            }
        }
        let rows = documents
            .into_iter()
            .map(|document| {
                let values = serde_json::to_value(document)
                    .map_err(|e| ApiError::new("execute", e))?
                    .as_object()
                    .cloned()
                    .ok_or_else(|| ApiError::new("execute", "MongoDB returned an invalid document"))?;
                Ok(columns
                    .iter()
                    .map(|column| values.get(column).cloned().unwrap_or(Value::Null))
                    .collect())
            })
            .collect::<std::result::Result<Vec<Vec<Value>>, ApiError>>()?;
        Ok(TablePage { columns, rows, page, page_size, total })
    }

    fn table(&self, columns: &[&str], rows: Vec<Vec<Value>>, started: Instant) -> QueryOutput {
        QueryOutput {
            columns: columns.iter().map(|s| s.to_string()).collect(),
            row_count: rows.len(),
            rows,
            truncated: false,
            elapsed_ms: started.elapsed().as_millis(),
            collection: None,
            pipeline: None,
        }
    }

    /// SHOW TABLES / SHOW DATABASES / DESCRIBE x / USE db
    async fn special(&self, sql: &str, started: Instant) -> Result<Option<QueryOutput>, ApiError> {
        let re = |p: &str| Regex::new(p).unwrap();
        let lower = sql.to_lowercase();
        let words: Vec<&str> = sql.split_whitespace().collect();
        if re(r"^show\s+(tables|collections)$").is_match(&lower) {
            let colls = self.collections().await?;
            let mut rows = vec![];
            for (name, kind) in colls {
                let n = self.count(&name).await;
                rows.push(vec![Value::String(name), Value::String(kind), n.map(|x| Value::Number(x.into())).unwrap_or(Value::Null)]);
            }
            return Ok(Some(self.table(&["collection", "type", "documents (estimated)"], rows, started)));
        }
        if re(r"^show\s+(databases|schemas)$").is_match(&lower) {
            let rows = self.databases().await.into_iter().map(|d| vec![Value::String(d)]).collect();
            return Ok(Some(self.table(&["database"], rows, started)));
        }
        let target = if words.len() == 2 && matches!(words[0].to_lowercase().as_str(), "describe" | "desc" | "explain") {
            Some(words[1])
        } else if words.len() == 4
            && (lower.starts_with("show columns from") || lower.starts_with("show fields from"))
        {
            Some(words[3])
        } else {
            None
        };
        if let Some(t) = target {
            let name = t.trim_matches(|c| c == '`' || c == '"' || c == '\'');
            let s = self.sample(name, true).await?;
            let rows = s
                .fields
                .iter()
                .map(|f| {
                    vec![
                        Value::String(f.name.clone()),
                        Value::String(f.ty.clone()),
                        Value::String(format!("{:.0}%", f.coverage * 100.0)),
                    ]
                })
                .collect();
            return Ok(Some(self.table(&["field", "type", "present in sample"], rows, started)));
        }
        if words.len() == 2 && words[0].eq_ignore_ascii_case("use") {
            let db = words[1].trim_matches(|c| c == '`' || c == '"');
            self.use_db(db).await?;
            return Ok(Some(self.table(&["database"], vec![vec![Value::String(db.to_string())]], started)));
        }
        Ok(None)
    }
}

#[derive(Serialize)]
pub struct TablePage {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub page: usize,
    #[serde(rename = "pageSize")]
    pub page_size: usize,
    pub total: u64,
}
