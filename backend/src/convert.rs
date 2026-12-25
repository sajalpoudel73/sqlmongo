//! BSON -> JSON conversion and result-set shaping (documents -> rows).

use std::collections::{HashMap, HashSet};

use bson::{spec::BinarySubtype, Bson, Document};
use serde_json::{Number, Value};

use crate::plan::{OutCol, Plan};

pub fn bson_type(b: &Bson) -> &'static str {
    match b {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Decimal128(_) => "decimal",
        _ => "other",
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn to_json(b: &Bson) -> Value {
    match b {
        Bson::Double(f) => match Number::from_f64(*f) {
            Some(n) => Value::Number(n),
            None => Value::String(f.to_string()),
        },
        Bson::String(s) => Value::String(s.clone()),
        Bson::Array(a) => Value::Array(a.iter().map(to_json).collect()),
        Bson::Document(d) => {
            let mut m = serde_json::Map::new();
            for (k, v) in d {
                m.insert(k.clone(), to_json(v));
            }
            Value::Object(m)
        }
        Bson::Boolean(x) => Value::Bool(*x),
        Bson::Null | Bson::Undefined => Value::Null,
        Bson::Int32(i) => Value::Number((*i).into()),
        Bson::Int64(i) => {
            if i.abs() <= (1i64 << 53) {
                Value::Number((*i).into())
            } else {
                Value::String(i.to_string())
            }
        }
        Bson::ObjectId(o) => Value::String(o.to_hex()),
        Bson::DateTime(d) => Value::String(
            d.try_to_rfc3339_string().unwrap_or_else(|_| d.timestamp_millis().to_string()),
        ),
        Bson::Decimal128(d) => Value::String(d.to_string()),
        Bson::Timestamp(t) => Value::String(format!("Timestamp({}, {})", t.time, t.increment)),
        Bson::RegularExpression(r) => Value::String(format!("/{}/{}", r.pattern, r.options)),
        Bson::Binary(bin) => {
            if matches!(bin.subtype, BinarySubtype::Uuid | BinarySubtype::UuidOld) && bin.bytes.len() == 16 {
                let h = hex(&bin.bytes);
                Value::String(format!(
                    "{}-{}-{}-{}-{}",
                    &h[0..8],
                    &h[8..12],
                    &h[12..16],
                    &h[16..20],
                    &h[20..32]
                ))
            } else {
                Value::String(format!("BinData({}, {})", u8::from(bin.subtype), hex(&bin.bytes)))
            }
        }
        Bson::JavaScriptCode(c) => Value::String(c.clone()),
        Bson::JavaScriptCodeWithScope(c) => Value::String(c.code.clone()),
        Bson::Symbol(s) => Value::String(s.clone()),
        Bson::MinKey => Value::String("MinKey".into()),
        Bson::MaxKey => Value::String("MaxKey".into()),
        Bson::DbPointer(_) => Value::String("DBPointer".into()),
    }
}

pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// Turn result documents into a SQL-like table. `sample` supplies field names for `*` columns
/// when the result is empty.
pub fn shape(plan: &Plan, docs: &[Document], sample: &HashMap<String, Vec<String>>) -> Table {
    // key order for each star column
    let mut star_keys: HashMap<String, Vec<String>> = HashMap::new();
    for c in &plan.columns {
        if let OutCol::Star { key, collection, .. } = c {
            let mut seen: HashSet<String> = HashSet::new();
            let mut keys: Vec<String> = vec![];
            for d in docs {
                if let Some(Bson::Document(sub)) = d.get(key) {
                    for k in sub.keys() {
                        if seen.insert(k.clone()) {
                            keys.push(k.clone());
                        }
                    }
                }
            }
            if keys.is_empty() {
                if let Some(fs) = sample.get(collection) {
                    keys = fs.iter().filter(|f| !f.contains('.')).cloned().collect();
                } else {
                    keys = plan.schema.iter().filter(|f| !f.contains('.')).cloned().collect();
                }
            }
            if let Some(pos) = keys.iter().position(|k| k == "_id") {
                let id = keys.remove(pos);
                keys.insert(0, id);
            }
            star_keys.insert(key.clone(), keys);
        }
    }
    let mut columns = vec![];
    for c in &plan.columns {
        match c {
            OutCol::Expr { name, .. } => columns.push(name.clone()),
            OutCol::Star { alias, key, qualify, .. } => {
                for k in &star_keys[key] {
                    columns.push(if *qualify { format!("{alias}.{k}") } else { k.clone() });
                }
            }
        }
    }
    let mut rows = Vec::with_capacity(docs.len());
    for d in docs {
        let mut row = Vec::with_capacity(columns.len());
        for c in &plan.columns {
            match c {
                OutCol::Expr { key, .. } => {
                    row.push(d.get(key).map(to_json).unwrap_or(Value::Null));
                }
                OutCol::Star { key, .. } => {
                    let sub = match d.get(key) {
                        Some(Bson::Document(s)) => Some(s),
                        _ => None,
                    };
                    for k in &star_keys[key] {
                        row.push(sub.and_then(|s| s.get(k)).map(to_json).unwrap_or(Value::Null));
                    }
                }
            }
        }
        rows.push(row);
    }
    Table { columns, rows }
}

/// Pretty `db.coll.aggregate([...])` text (MongoDB extended JSON, relaxed mode).
pub fn pipeline_text(collection: &str, pipeline: &[Document]) -> String {
    let arr: Vec<Value> = pipeline
        .iter()
        .map(|d| Bson::Document(d.clone()).into_relaxed_extjson())
        .collect();
    let body = serde_json::to_string_pretty(&Value::Array(arr)).unwrap_or_default();
    let simple = !collection.is_empty()
        && collection.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !collection.chars().next().unwrap().is_ascii_digit();
    let target = if simple {
        format!("db.{collection}")
    } else {
        format!("db.getCollection({})", serde_json::to_string(collection).unwrap())
    };
    format!("{target}.aggregate({body})")
}
