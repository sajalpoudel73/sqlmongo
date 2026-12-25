//! SQL expression -> MongoDB translation.
//!
//! Two flavours are produced:
//!   * aggregation expressions (`{$add: [...]}`, "$field", ...) via `Tr::expr`
//!   * query documents (`{field: {$gt: 5}}`) via `Tr::match_doc`, used for `$match`
//!     so that MongoDB can use indexes where possible.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Result};
use bson::oid::ObjectId;
use bson::{Bson, Document};
use regex::Regex;
use sqlparser::ast::{
    BinaryOperator as BinOp, CeilFloorKind, DateTimeField, DuplicateTreatment, Expr, Function,
    FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments, InTarget, Interval,
    ObjectNamePart, TrimWhereField, UnaryOperator as UnOp, Value as SqlValue, AccessExpr,
};

// ---------------------------------------------------------------------------
// small bson helpers
// ---------------------------------------------------------------------------

pub fn d1(op: &str, v: Bson) -> Bson {
    let mut m = Document::new();
    m.insert(op, v);
    Bson::Document(m)
}
pub fn dn(op: &str, args: Vec<Bson>) -> Bson {
    d1(op, Bson::Array(args))
}
pub fn lit(v: impl Into<Bson>) -> Bson {
    d1("$literal", v.into())
}
fn s(v: &str) -> Bson {
    Bson::String(v.to_string())
}

fn is_null_expr(value: Bson) -> Bson {
    dn(
        "$or",
        vec![
            dn("$lte", vec![value.clone(), Bson::Null]),
            dn("$eq", vec![value, lit(Bson::Array(vec![]))]),
        ],
    )
}

fn is_not_null_expr(value: Bson) -> Bson {
    dn(
        "$and",
        vec![
            dn("$gt", vec![value.clone(), Bson::Null]),
            dn("$ne", vec![value, lit(Bson::Array(vec![]))]),
        ],
    )
}

/// Make a value safe to use as the value of a `$project` field (a bare number or
/// boolean would be read as an include/exclude flag).
pub fn proj_safe(v: Bson) -> Bson {
    match v {
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Boolean(_) | Bson::Null => lit(v),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// AST helpers
// ---------------------------------------------------------------------------

pub fn ident_parts(e: &Expr) -> Option<Vec<String>> {
    if let Expr::CompoundFieldAccess { root, access_chain } = e {
        if let Some(mut parts) = ident_parts(root) {
            for access in access_chain {
                if let AccessExpr::Dot(Expr::Identifier(id)) = access {
                    parts.push(id.value.clone());
                } else {
                    return None;
                }
            }
            return Some(parts);
        }
    }
    let idents: Vec<&sqlparser::ast::Ident> = match e {
        Expr::Identifier(i) => vec![i],
        Expr::CompoundIdentifier(v) => v.iter().collect(),
        _ => return None,
    };
    let mut out = vec![];
    for i in idents {
        if i.quote_style.is_some() && i.value.contains('.') {
            out.extend(i.value.split('.').map(|x| x.to_string()));
        } else {
            out.push(i.value.clone());
        }
    }
    Some(out)
}

pub fn unnest(e: &Expr) -> &Expr {
    match e {
        Expr::Nested(x) => unnest(x),
        other => other,
    }
}

pub fn fn_name(f: &Function) -> String {
    f.name
        .0
        .last()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => i.value.to_lowercase(),
            #[allow(unreachable_patterns)]
            _ => String::new(),
        })
        .unwrap_or_default()
}

pub fn is_agg_name(n: &str) -> bool {
    matches!(
        n,
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "group_concat"
            | "string_agg"
            | "listagg"
            | "array_agg"
            | "json_arrayagg"
            | "json_agg"
            | "collect_list"
            | "stddev"
            | "stddev_pop"
            | "stddev_samp"
            | "std"
    )
}

fn fn_arg_list(f: &Function) -> Result<(&[FunctionArg], bool, Vec<&FunctionArgumentClause>)> {
    match &f.args {
        FunctionArguments::None => Ok((&[], false, vec![])),
        FunctionArguments::Subquery(_) => bail!("Subqueries are not supported"),
        FunctionArguments::List(l) => Ok((
            &l.args,
            matches!(l.duplicate_treatment, Some(DuplicateTreatment::Distinct)),
            l.clauses.iter().collect(),
        )),
    }
}

fn arg_exprs(args: &[FunctionArg]) -> Result<Vec<&FunctionArgExpr>> {
    args.iter()
        .map(|a| match a {
            FunctionArg::Unnamed(x) => Ok(x),
            _ => bail!("Named function arguments are not supported"),
        })
        .collect()
}

/// Direct sub-expressions of an expression (for the node kinds we understand).
pub fn children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::BinaryOp { left, right, .. } => vec![left, right],
        Expr::UnaryOp { expr, .. }
        | Expr::Nested(expr)
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr)
        | Expr::IsUnknown(expr)
        | Expr::IsNotUnknown(expr)
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Extract { expr, .. }
        | Expr::Ceil { expr, .. }
        | Expr::Floor { expr, .. }
        | Expr::Collate { expr, .. } => vec![expr],
        Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => vec![a, b],
        Expr::Between { expr, low, high, .. } => vec![expr, low, high],
        Expr::In { expr, target, .. } => {
            let mut v: Vec<&Expr> = vec![expr];
            if let InTarget::List(l) = target {
                v.extend(l.iter());
            }
            v
        }
        Expr::Like { expr, pattern, .. }
        | Expr::ILike { expr, pattern, .. }
        | Expr::RLike { expr, pattern, .. } => vec![expr, pattern],
        Expr::Function(f) => {
            let mut v = vec![];
            if let FunctionArguments::List(l) = &f.args {
                for a in &l.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) = a {
                        v.push(x);
                    }
                }
            }
            v
        }
        Expr::Case { operand, conditions, else_result, .. } => {
            let mut v: Vec<&Expr> = vec![];
            if let Some(o) = operand {
                v.push(o);
            }
            for c in conditions {
                v.push(&c.condition);
                v.push(&c.result);
            }
            if let Some(x) = else_result {
                v.push(x);
            }
            v
        }
        Expr::Substring { expr, substring_from, substring_for, .. } => {
            let mut v: Vec<&Expr> = vec![expr];
            if let Some(x) = substring_from {
                v.push(x);
            }
            if let Some(x) = substring_for {
                v.push(x);
            }
            v
        }
        Expr::Trim { expr, trim_what, .. } => {
            let mut v: Vec<&Expr> = vec![expr];
            if let Some(x) = trim_what {
                v.push(x);
            }
            v
        }
        Expr::Position { expr, r#in } => vec![expr, r#in],
        Expr::Interval(iv) => vec![&iv.value],
        _ => vec![],
    }
}

pub fn contains_agg(e: &Expr) -> bool {
    if let Expr::Function(f) = e {
        if is_agg_name(&fn_name(f)) && f.over.is_none() {
            return true;
        }
    }
    children(e).into_iter().any(contains_agg)
}

pub fn collect_cols(e: &Expr, out: &mut Vec<Vec<String>>) {
    if let Some(p) = ident_parts(e) {
        out.push(p);
        return;
    }
    for c in children(e) {
        collect_cols(c, out);
    }
}

pub fn split_and(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::BinaryOp { left, op: BinOp::And, right } => {
            split_and(left, out);
            split_and(right, out);
        }
        Expr::Nested(inner) if matches!(unnest(inner), Expr::BinaryOp { op: BinOp::And, .. }) => {
            split_and(inner, out)
        }
        other => out.push(other.clone()),
    }
}

// ---------------------------------------------------------------------------
// literals
// ---------------------------------------------------------------------------

fn str_value(v: &SqlValue) -> Option<&str> {
    match v {
        SqlValue::SingleQuotedString(x)
        | SqlValue::DoubleQuotedString(x)
        | SqlValue::EscapedStringLiteral(x)
        | SqlValue::NationalStringLiteral(x)
        | SqlValue::UnicodeStringLiteral(x) => Some(x),
        _ => None,
    }
}

pub fn str_literal(e: &Expr) -> Option<&str> {
    match unnest(e) {
        Expr::Value(v) => str_value(&v.value),
        _ => None,
    }
}

fn num_bson(txt: &str) -> Result<Bson> {
    if let Ok(i) = txt.parse::<i64>() {
        return Ok(if i >= i32::MIN as i64 && i <= i32::MAX as i64 {
            Bson::Int32(i as i32)
        } else {
            Bson::Int64(i)
        });
    }
    txt.parse::<f64>()
        .map(Bson::Double)
        .map_err(|_| anyhow!("Invalid number: {txt}"))
}

fn date_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(\d{4})-(\d{2})-(\d{2})(?:[ T](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?)?\s*(Z|[+-]\d{2}:?\d{2})?$",
        )
        .unwrap()
    })
}

/// Parse ISO-like date / datetime strings. Naive values are treated as UTC.
pub fn parse_date(txt: &str) -> Option<bson::DateTime> {
    use chrono::NaiveDate;
    let c = date_regex().captures(txt.trim())?;
    let g = |i: usize| c.get(i).map(|m| m.as_str());
    let y: i32 = g(1)?.parse().ok()?;
    let mo: u32 = g(2)?.parse().ok()?;
    let d: u32 = g(3)?.parse().ok()?;
    let h: u32 = g(4).map(|x| x.parse().unwrap_or(0)).unwrap_or(0);
    let mi: u32 = g(5).map(|x| x.parse().unwrap_or(0)).unwrap_or(0);
    let se: u32 = g(6).map(|x| x.parse().unwrap_or(0)).unwrap_or(0);
    let nanos: u32 = g(7)
        .map(|x| format!("{:0<9}", x).parse().unwrap_or(0))
        .unwrap_or(0);
    let naive = NaiveDate::from_ymd_opt(y, mo, d)?.and_hms_nano_opt(h, mi, se, nanos)?;
    let mut ms = naive.and_utc().timestamp_millis();
    if let Some(z) = g(8) {
        if z != "Z" {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let digits: String = z[1..].chars().filter(|c| c.is_ascii_digit()).collect();
            let oh: i64 = digits[0..2].parse().ok()?;
            let om: i64 = digits[2..4].parse().ok()?;
            ms -= sign * (oh * 3600 + om * 60) * 1000;
        }
    }
    Some(bson::DateTime::from_millis(ms))
}

fn is_hex24(x: &str) -> bool {
    x.len() == 24 && x.chars().all(|c| c.is_ascii_hexdigit())
}

/// If `e` is a constant, the BSON values it may stand for. A string that looks like an
/// ObjectId or an ISO date may be stored either as a string or as that BSON type, so we
/// return every plausible variant and the caller matches any of them.
pub fn const_variants(e: &Expr) -> Option<Vec<Bson>> {
    match unnest(e) {
        Expr::Value(v) => match &v.value {
            SqlValue::Number(n, _) => num_bson(n).ok().map(|b| vec![b]),
            SqlValue::Boolean(b) => Some(vec![Bson::Boolean(*b)]),
            other => {
                let t = str_value(other)?;
                let mut out = vec![Bson::String(t.to_string())];
                if is_hex24(t) {
                    if let Ok(o) = ObjectId::parse_str(t) {
                        out.push(Bson::ObjectId(o));
                    }
                }
                if let Some(dt) = parse_date(t) {
                    out.push(Bson::DateTime(dt));
                }
                Some(out)
            }
        },
        Expr::UnaryOp { op: UnOp::Minus, expr } => match const_variants(expr)?.as_slice() {
            [Bson::Int32(i)] => Some(vec![Bson::Int32(-*i)]),
            [Bson::Int64(i)] => Some(vec![Bson::Int64(-*i)]),
            [Bson::Double(f)] => Some(vec![Bson::Double(-*f)]),
            _ => None,
        },
        Expr::UnaryOp { op: UnOp::Plus, expr } => const_variants(expr),
        Expr::TypedString(ts) => {
            let t = str_value(&ts.value.value)?;
            parse_date(t).map(|d| vec![Bson::DateTime(d)])
        }
        Expr::Function(f) => {
            let name = fn_name(f);
            let (args, _, _) = fn_arg_list(f).ok()?;
            if args.len() != 1 {
                return None;
            }
            let txt = match &args[0] {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) => str_literal(x)?,
                _ => return None,
            };
            match name.as_str() {
                "objectid" | "oid" | "object_id" => {
                    ObjectId::parse_str(txt).ok().map(|o| vec![Bson::ObjectId(o)])
                }
                "date" | "isodate" | "datetime" | "timestamp" | "to_date" => {
                    parse_date(txt).map(|d| vec![Bson::DateTime(d)])
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_null_lit(e: &Expr) -> bool {
    matches!(unnest(e), Expr::Value(v) if matches!(v.value, SqlValue::Null))
}

fn bson_type_name(b: &Bson) -> &'static str {
    match b {
        Bson::String(_) => "string",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Boolean(_) => "bool",
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => "number",
        _ => "other",
    }
}

fn like_to_regex(pat: &str, escape: char) -> String {
    let mut out = String::from("^");
    let mut it = pat.chars().peekable();
    while let Some(c) = it.next() {
        if c == escape {
            if let Some(n) = it.next() {
                out.push_str(&regex::escape(&n.to_string()));
                continue;
            }
        }
        match c {
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            o => out.push_str(&regex::escape(&o.to_string())),
        }
    }
    out.push('$');
    out
}

fn mk_regex(pattern: String, options: &str) -> Bson {
    Bson::RegularExpression(bson::Regex { pattern, options: options.to_string() })
}

// ---------------------------------------------------------------------------
// translator state
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Debug)]
pub enum Mode {
    /// Fields live under their table alias (multi-table) or at the document root.
    Plain,
    /// Fields at the document root regardless of alias (pushed-down filters, join sub-pipelines).
    Bare,
    /// Inside a `$lookup` sub-pipeline for the given (new) alias; other aliases become `let` vars.
    Lookup(String),
    /// Inside ARRAY_ANY/ARRAY_ALL predicates: bare identifiers refer to $$this element fields.
    Element,
    /// After `$group`: group keys live in `_id.gN`, aggregates in `aN`.
    Post,
}

#[derive(Clone, Copy, PartialEq)]
pub enum AccKind {
    Count,
    Null,
    Array,
}

pub struct Acc {
    pub spec: Bson,
    pub post: Bson,
    pub kind: AccKind,
}

#[derive(Default)]
pub struct AggState {
    pub keys: Vec<(String, Bson)>,
    pub accs: Vec<Acc>,
    pub idx: HashMap<String, usize>,
}

pub struct Tr<'a> {
    pub aliases: Vec<(String, String)>, // (alias, collection)
    pub multi: bool,
    pub fields: &'a HashMap<String, HashSet<String>>,
    pub mode: Mode,
    pub lets: Vec<(String, String)>,
    pub agg: Option<AggState>,
    pub select_aliases: HashMap<String, Expr>,
    pub alias_ok: bool,
    pub element_scope: bool,
}

impl<'a> Tr<'a> {
    pub fn new(
        aliases: Vec<(String, String)>,
        fields: &'a HashMap<String, HashSet<String>>,
    ) -> Self {
        let multi = aliases.len() > 1;
        Tr {
            aliases,
            multi,
            fields,
            mode: Mode::Plain,
            lets: vec![],
            agg: None,
            select_aliases: HashMap::new(),
            alias_ok: false,
            element_scope: false,
        }
    }

    fn find_alias(&self, name: &str) -> Option<String> {
        self.aliases
            .iter()
            .find(|(a, _)| a == name)
            .or_else(|| self.aliases.iter().find(|(a, _)| a.eq_ignore_ascii_case(name)))
            .map(|(a, _)| a.clone())
    }

    /// Resolve identifier parts to (table alias, field path).
    pub fn resolve(&self, parts: &[String]) -> Result<(String, String)> {
        if parts.len() == 1 && self.element_scope {
            return Ok(("".to_string(), parts[0].clone()));
        }
        if parts.len() == 1 {
            if let Some(a) = self.find_alias(&parts[0]) {
                let coll = self.aliases.iter().find(|(x, _)| x == &a).map(|(_, c)| c.as_str()).unwrap_or("");
                if coll.is_empty() {
                    return Ok((a, String::new()));
                }
            }
        }
        if parts.len() >= 2 {
            if let Some(a) = self.find_alias(&parts[0]) {
                return Ok((a, parts[1..].join(".")));
            }
        }
        if !self.multi {
            return Ok((self.aliases[0].0.clone(), parts.join(".")));
        }
        let first = &parts[0];
        let cands: Vec<&String> = self
            .aliases
            .iter()
            .filter(|(_, coll)| self.fields.get(coll).map(|f| f.contains(first)).unwrap_or(false))
            .map(|(a, _)| a)
            .collect();
        match cands.len() {
            1 => Ok((cands[0].clone(), parts.join("."))),
            0 => bail!(
                "Unknown column '{}': with several tables, qualify it with a table alias (e.g. {}.{})",
                parts.join("."),
                self.aliases[0].0,
                parts.join(".")
            ),
            _ => bail!(
                "Column '{}' is ambiguous (found in {}); qualify it with a table alias",
                parts.join("."),
                cands.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    /// Set of table aliases an expression refers to.
    pub fn alias_set(&self, e: &Expr) -> Result<HashSet<String>> {
        let mut cols = vec![];
        collect_cols(e, &mut cols);
        let mut out = HashSet::new();
        for c in cols {
            out.insert(self.resolve(&c)?.0);
        }
        Ok(out)
    }

    pub fn expr_in(&mut self, mode: Mode, e: &Expr) -> Result<Bson> {
        let old = std::mem::replace(&mut self.mode, mode);
        let r = self.expr(e);
        self.mode = old;
        r
    }

    fn col_expr(&mut self, parts: &[String]) -> Result<Bson> {
        let (alias, path) = self.resolve(parts)?;
        Ok(match self.mode.clone() {
            Mode::Element => {
                if path.is_empty() {
                    Bson::String("$$this".to_string())
                } else {
                    Bson::String(format!("$$this.{path}"))
                }
            }
            Mode::Plain | Mode::Post => {
                if self.multi {
                    if path.is_empty() {
                        Bson::String(format!("${alias}"))
                    } else {
                        Bson::String(format!("${alias}.{path}"))
                    }
                } else {
                    Bson::String(format!("${path}"))
                }
            }
            Mode::Bare => Bson::String(format!("${path}")),
            Mode::Lookup(new) => {
                if alias == new {
                    Bson::String(format!("${path}"))
                } else {
                    let src = format!("${alias}.{path}");
                    let name = match self.lets.iter().find(|(_, v)| *v == src) {
                        Some((n, _)) => n.clone(),
                        None => {
                            let n = format!("v{}", self.lets.len());
                            self.lets.push((n.clone(), src));
                            n
                        }
                    };
                    Bson::String(format!("$${name}"))
                }
            }
        })
    }

    /// Query-language field path for a column expression (None if `e` is not a column).
    fn query_path(&self, e: &Expr) -> Result<Option<String>> {
        let Some(parts) = ident_parts(unnest(e)) else { return Ok(None) };
        let (alias, path) = self.resolve(&parts)?;
        Ok(match self.mode {
            Mode::Plain => Some(if self.multi { format!("{alias}.{path}") } else { path }),
            Mode::Bare => Some(path),
            _ => None,
        })
    }

    // -----------------------------------------------------------------------
    // aggregation expressions
    // -----------------------------------------------------------------------

    pub fn expr(&mut self, e: &Expr) -> Result<Bson> {
        if self.alias_ok {
            if let Expr::Identifier(id) = e {
                if let Some(target) = self.select_aliases.get(&id.value.to_lowercase()).cloned() {
                    if target.to_string() != e.to_string() {
                        self.alias_ok = false;
                        let r = self.expr(&target);
                        self.alias_ok = true;
                        return r;
                    }
                }
            }
        }
        if self.mode == Mode::Post {
            if let Some(b) = self.post_intercept(e)? {
                return Ok(b);
            }
        }
        match e {
            Expr::CompoundFieldAccess { root, access_chain } => {
                let mut result = self.expr(root)?;
                for access in access_chain {
                    match access {
                        AccessExpr::Dot(Expr::Identifier(id)) => {
                            let mut get = Document::new();
                            get.insert("field", Bson::String(id.value.clone()));
                            get.insert("input", result);
                            result = d1("$getField", Bson::Document(get));
                        }
                        _ => bail!("Unsupported field access: {e}"),
                    }
                }
                Ok(result)
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts = ident_parts(e).unwrap();
                self.col_expr(&parts)
            }
            Expr::Nested(x) => self.expr(x),
            Expr::Value(v) => match &v.value {
                SqlValue::Number(n, _) => num_bson(n),
                SqlValue::Boolean(b) => Ok(Bson::Boolean(*b)),
                SqlValue::Null => Ok(Bson::Null),
                SqlValue::Placeholder(p) => bail!("Query parameters ({p}) are not supported"),
                other => match str_value(other) {
                    Some(t) => Ok(lit(t)),
                    None => bail!("Unsupported literal: {}", e),
                },
            },
            Expr::TypedString(ts) => {
                let t = str_value(&ts.value.value).ok_or_else(|| anyhow!("Unsupported literal: {e}"))?;
                let dt = ts.data_type.to_string().to_lowercase();
                if dt.starts_with("date") || dt.starts_with("timestamp") {
                    match parse_date(t) {
                        Some(d) => Ok(Bson::DateTime(d)),
                        None => bail!("Invalid date literal '{t}' (expected YYYY-MM-DD[ HH:MM:SS])"),
                    }
                } else {
                    Ok(lit(t))
                }
            }
            Expr::UnaryOp { op, expr } => match op {
                UnOp::Minus => match const_variants(e) {
                    Some(v) if v.len() == 1 => Ok(v[0].clone()),
                    _ => Ok(dn("$multiply", vec![self.expr(expr)?, Bson::Int32(-1)])),
                },
                UnOp::Plus => self.expr(expr),
                UnOp::Not | UnOp::BangNot => Ok(dn("$not", vec![self.expr(expr)?])),
                other => bail!("Unsupported operator: {other}"),
            },
            Expr::BinaryOp { left, op, right } => self.binary(e, left, op, right),
            Expr::IsNull(x) => Ok(is_null_expr(self.expr(x)?)),
            Expr::IsNotNull(x) => Ok(is_not_null_expr(self.expr(x)?)),
            Expr::IsTrue(x) => Ok(dn("$eq", vec![self.expr(x)?, Bson::Boolean(true)])),
            Expr::IsNotTrue(x) => Ok(dn("$ne", vec![self.expr(x)?, Bson::Boolean(true)])),
            Expr::IsFalse(x) => Ok(dn("$eq", vec![self.expr(x)?, Bson::Boolean(false)])),
            Expr::IsNotFalse(x) => Ok(dn("$ne", vec![self.expr(x)?, Bson::Boolean(false)])),
            Expr::In { expr, target, negated, .. } => {
                let list = match target {
                    InTarget::List(l) => l,
                    _ => bail!("IN (subquery) is not supported; use a JOIN instead"),
                };
                let lhs = self.expr(expr)?;
                let mut all_const = true;
                let mut flat: Vec<Bson> = vec![];
                for x in list {
                    if is_null_lit(x) {
                        continue;
                    }
                    match const_variants(x) {
                        Some(v) => flat.extend(v),
                        None => {
                            all_const = false;
                            break;
                        }
                    }
                }
                let arr = if all_const {
                    lit(Bson::Array(flat))
                } else {
                    let mut v = vec![];
                    for x in list {
                        v.push(self.expr(x)?);
                    }
                    Bson::Array(v)
                };
                let r = dn("$in", vec![lhs, arr]);
                Ok(if *negated { dn("$not", vec![r]) } else { r })
            }
            Expr::Between { expr, negated, low, high } => {
                let a = self.cmp_expr(">=", expr, low)?;
                let b = self.cmp_expr("<=", expr, high)?;
                let r = dn("$and", vec![a, b]);
                Ok(if *negated { dn("$not", vec![r]) } else { r })
            }
            Expr::Like { negated, expr, pattern, escape_char, .. } => {
                self.like_expr(expr, pattern, escape_char.as_deref(), *negated, true)
            }
            Expr::ILike { negated, expr, pattern, escape_char, .. } => {
                self.like_expr(expr, pattern, escape_char.as_deref(), *negated, true)
            }
            Expr::RLike { negated, expr, pattern, .. } => {
                let pat = str_literal(pattern)
                    .ok_or_else(|| anyhow!("REGEXP pattern must be a string literal"))?;
                let input = self.expr(expr)?;
                Ok(self.regex_match(input, pat.to_string(), "", *negated))
            }
            Expr::Function(f) => self.function(f),
            Expr::Case { operand, conditions, else_result, .. } => {
                let op = match operand {
                    Some(o) => Some(self.expr(o)?),
                    None => None,
                };
                let mut branches = vec![];
                for cw in conditions {
                    let c = match &op {
                        Some(o) => dn("$eq", vec![o.clone(), self.expr(&cw.condition)?]),
                        None => self.expr(&cw.condition)?,
                    };
                    let mut b = Document::new();
                    b.insert("case", c);
                    b.insert("then", self.expr(&cw.result)?);
                    branches.push(Bson::Document(b));
                }
                let default = match else_result {
                    Some(x) => self.expr(x)?,
                    None => Bson::Null,
                };
                let mut sw = Document::new();
                sw.insert("branches", Bson::Array(branches));
                sw.insert("default", default);
                Ok(d1("$switch", Bson::Document(sw)))
            }
            Expr::Cast { expr, data_type, .. } => self.convert(expr, &data_type.to_string()),
            Expr::Convert { expr, data_type: Some(dt), .. } => self.convert(expr, &dt.to_string()),
            Expr::Extract { field, expr, .. } => {
                let x = self.expr(expr)?;
                let op = match field {
                    DateTimeField::Year | DateTimeField::Years => "$year",
                    DateTimeField::Month | DateTimeField::Months => "$month",
                    DateTimeField::Day | DateTimeField::Days => "$dayOfMonth",
                    DateTimeField::Hour | DateTimeField::Hours => "$hour",
                    DateTimeField::Minute | DateTimeField::Minutes => "$minute",
                    DateTimeField::Second | DateTimeField::Seconds => "$second",
                    DateTimeField::Millisecond | DateTimeField::Milliseconds => "$millisecond",
                    DateTimeField::Week(_) | DateTimeField::Weeks => "$week",
                    DateTimeField::IsoWeek => "$isoWeek",
                    DateTimeField::DayOfWeek | DateTimeField::Dow => "$dayOfWeek",
                    DateTimeField::DayOfYear | DateTimeField::Doy => "$dayOfYear",
                    DateTimeField::Quarter => {
                        return Ok(d1(
                            "$ceil",
                            dn("$divide", vec![d1("$month", x), Bson::Int32(3)]),
                        ))
                    }
                    DateTimeField::Epoch => {
                        return Ok(dn("$divide", vec![d1("$toLong", x), Bson::Int32(1000)]))
                    }
                    other => bail!("EXTRACT({other} ...) is not supported"),
                };
                Ok(d1(op, x))
            }
            Expr::Ceil { expr, field } | Expr::Floor { expr, field } => {
                let is_ceil = matches!(e, Expr::Ceil { .. });
                match field {
                    CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) => {}
                    _ => bail!("CEIL/FLOOR with a unit or scale is not supported; use ROUND/TRUNCATE"),
                }
                Ok(d1(if is_ceil { "$ceil" } else { "$floor" }, self.expr(expr)?))
            }
            Expr::Substring { expr, substring_from, substring_for, .. } => {
                let from = match substring_from {
                    Some(f) => self.expr(f)?,
                    None => Bson::Int32(1),
                };
                let len = match substring_for {
                    Some(l) => Some(self.expr(l)?),
                    None => None,
                };
                let x = self.expr(expr)?;
                Ok(substr(x, from, len))
            }
            Expr::Trim { trim_where, trim_what, expr, trim_characters } => {
                let mut m = Document::new();
                m.insert("input", self.expr(expr)?);
                if let Some(w) = trim_what {
                    m.insert("chars", self.expr(w)?);
                } else if let Some(cs) = trim_characters {
                    if let Some(c) = cs.first() {
                        m.insert("chars", self.expr(c)?);
                    }
                }
                let op = match trim_where {
                    Some(TrimWhereField::Leading) => "$ltrim",
                    Some(TrimWhereField::Trailing) => "$rtrim",
                    _ => "$trim",
                };
                Ok(d1(op, Bson::Document(m)))
            }
            Expr::Position { expr, r#in } => {
                let a = self.expr(expr)?;
                let b = self.expr(r#in)?;
                Ok(dn("$add", vec![dn("$indexOfCP", vec![b, a]), Bson::Int32(1)]))
            }
            Expr::Subquery(_) | Expr::Exists { .. } => {
                bail!("Subqueries are not supported; use a JOIN instead")
            }
            other => bail!("Unsupported expression: {other}"),
        }
    }

    fn binary(&mut self, whole: &Expr, left: &Expr, op: &BinOp, right: &Expr) -> Result<Bson> {
        // date arithmetic: <date> +/- INTERVAL n unit
        if matches!(op, BinOp::Plus | BinOp::Minus) {
            if let Expr::Interval(iv) = unnest(right) {
                let start = self.expr(left)?;
                return self.date_shift(start, iv, matches!(op, BinOp::Minus));
            }
            if let (Expr::Interval(iv), BinOp::Plus) = (unnest(left), op) {
                let start = self.expr(right)?;
                return self.date_shift(start, iv, false);
            }
        }
        match op {
            BinOp::And => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                Ok(dn("$and", vec![a, b]))
            }
            BinOp::Or => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                Ok(dn("$or", vec![a, b]))
            }
            BinOp::Xor => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                Ok(dn("$ne", vec![d1("$toBool", a), d1("$toBool", b)]))
            }
            BinOp::Eq => self.cmp_expr("=", left, right),
            BinOp::NotEq => self.cmp_expr("!=", left, right),
            BinOp::Gt => self.cmp_expr(">", left, right),
            BinOp::GtEq => self.cmp_expr(">=", left, right),
            BinOp::Lt => self.cmp_expr("<", left, right),
            BinOp::LtEq => self.cmp_expr("<=", left, right),
            BinOp::Spaceship => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                Ok(dn("$eq", vec![a, b]))
            }
            BinOp::Plus | BinOp::Minus | BinOp::Multiply | BinOp::Divide | BinOp::Modulo => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                let name = match op {
                    BinOp::Plus => "$add",
                    BinOp::Minus => "$subtract",
                    BinOp::Multiply => "$multiply",
                    BinOp::Divide => "$divide",
                    _ => "$mod",
                };
                Ok(dn(name, vec![a, b]))
            }
            BinOp::MyIntegerDivide | BinOp::DuckIntegerDivide => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                Ok(d1("$trunc", dn("$divide", vec![a, b])))
            }
            BinOp::StringConcat => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                Ok(dn("$concat", vec![a, b]))
            }
            _ => bail!("Unsupported operator in: {whole}"),
        }
    }

    fn date_shift(&mut self, start: Bson, iv: &Interval, subtract: bool) -> Result<Bson> {
        let unit = match &iv.leading_field {
            Some(DateTimeField::Year | DateTimeField::Years) => "year",
            Some(DateTimeField::Quarter) => "quarter",
            Some(DateTimeField::Month | DateTimeField::Months) => "month",
            Some(DateTimeField::Week(_) | DateTimeField::Weeks) => "week",
            Some(DateTimeField::Day | DateTimeField::Days) | None => "day",
            Some(DateTimeField::Hour | DateTimeField::Hours) => "hour",
            Some(DateTimeField::Minute | DateTimeField::Minutes) => "minute",
            Some(DateTimeField::Second | DateTimeField::Seconds) => "second",
            Some(DateTimeField::Millisecond | DateTimeField::Milliseconds) => "millisecond",
            Some(other) => bail!("Unsupported INTERVAL unit: {other}"),
        };
        let amount = match str_literal(&iv.value).and_then(|t| t.trim().parse::<i64>().ok()) {
            Some(n) => num_bson(&n.to_string())?,
            None => self.expr(&iv.value)?,
        };
        let mut m = Document::new();
        m.insert("startDate", start);
        m.insert("unit", unit);
        m.insert("amount", amount);
        Ok(d1(if subtract { "$dateSubtract" } else { "$dateAdd" }, Bson::Document(m)))
    }

    fn convert(&mut self, expr: &Expr, ty: &str) -> Result<Bson> {
        let t = ty.to_lowercase();
        let to = if t.starts_with("int")
            || t.starts_with("bigint")
            || t.starts_with("smallint")
            || t.starts_with("tinyint")
            || t.starts_with("signed")
            || t.starts_with("unsigned")
        {
            "long"
        } else if t.starts_with("float")
            || t.starts_with("double")
            || t.starts_with("real")
            || t.starts_with("decimal")
            || t.starts_with("numeric")
            || t.starts_with("number")
        {
            "double"
        } else if t.starts_with("char")
            || t.starts_with("varchar")
            || t.starts_with("text")
            || t.starts_with("string")
            || t.starts_with("nchar")
            || t.starts_with("nvarchar")
        {
            "string"
        } else if t.starts_with("date") || t.starts_with("timestamp") {
            "date"
        } else if t.starts_with("bool") {
            "bool"
        } else if t.starts_with("objectid") {
            "objectId"
        } else {
            bail!("CAST to {ty} is not supported")
        };
        let mut m = Document::new();
        m.insert("input", self.expr(expr)?);
        m.insert("to", to);
        m.insert("onError", Bson::Null);
        m.insert("onNull", Bson::Null);
        Ok(d1("$convert", Bson::Document(m)))
    }

    fn regex_match(&self, input: Bson, pattern: String, options: &str, negated: bool) -> Bson {
        let mut conv = Document::new();
        conv.insert("input", input);
        conv.insert("to", "string");
        conv.insert("onError", Bson::Null);
        conv.insert("onNull", Bson::Null);
        let mut m = Document::new();
        m.insert("input", d1("$convert", Bson::Document(conv)));
        m.insert("regex", pattern);
        if !options.is_empty() {
            m.insert("options", options);
        }
        let r = d1("$regexMatch", Bson::Document(m));
        if negated {
            dn("$not", vec![r])
        } else {
            r
        }
    }

    fn like_expr(
        &mut self,
        expr: &Expr,
        pattern: &Expr,
        escape: Option<&Expr>,
        negated: bool,
        _ci: bool,
    ) -> Result<Bson> {
        let pat = str_literal(pattern).ok_or_else(|| anyhow!("LIKE pattern must be a string literal"))?;
        let esc = escape.and_then(str_literal).and_then(|e| e.chars().next()).unwrap_or('\\');
        let input = self.expr(expr)?;
        Ok(self.regex_match(input, like_to_regex(pat, esc), "is", negated))
    }

    /// Comparison in aggregation-expression form. For `column <op> constant` we add a type
    /// guard so that cross-type BSON ordering (e.g. date > "string") cannot leak into results.
    pub fn cmp_expr(&mut self, op: &str, l: &Expr, r: &Expr) -> Result<Bson> {
        if is_null_lit(l) || is_null_lit(r) {
            bail!("Comparing with NULL is never true in SQL. Use IS NULL / IS NOT NULL instead");
        }
        let mop = |o: &str| match o {
            "=" => "$eq",
            "!=" => "$ne",
            ">" => "$gt",
            ">=" => "$gte",
            "<" => "$lt",
            _ => "$lte",
        };
        
        let l_col = ident_parts(unnest(l)).is_some();
        let r_col = ident_parts(unnest(r)).is_some();
        let (col, cst, op) = if l_col && const_variants(r).is_some() {
            (Some(l), const_variants(r), op)
        } else if r_col && const_variants(l).is_some() {
            (Some(r), const_variants(l), mirror(op))
        } else {
            (None, None, op)
        };
        if let (Some(col), Some(variants)) = (col, cst) {
            let lhs = self.expr(col)?;
            let mut parts = vec![];
            for v in variants {
                let guard = match &v {
                    Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => dn(
                        "$in",
                        vec![
                            d1("$type", lhs.clone()),
                            Bson::Array(vec![s("int"), s("long"), s("double"), s("decimal")]),
                        ],
                    ),
                    other => dn("$eq", vec![d1("$type", lhs.clone()), s(bson_type_name(other))]),
                };
                let val = match &v {
                    Bson::String(t) => lit(t.as_str()),
                    other => other.clone(),
                };
                parts.push(dn("$and", vec![guard, dn(mop(op), vec![lhs.clone(), val])]));
            }
            return Ok(if parts.len() == 1 {
                parts.pop().unwrap()
            } else if op == "!=" {
                // a != x holds when it differs from every variant (and is non-null)
                dn("$and", parts)
            } else {
                dn("$or", parts)
            });
        }
        let (a, b) = (self.expr(l)?, self.expr(r)?);
        // column = column joins: keep SQL's "NULL never equals NULL"
        Ok(dn(mop(op), vec![a, b]))
    }

    // -----------------------------------------------------------------------
    // functions
    // -----------------------------------------------------------------------

    fn function(&mut self, f: &Function) -> Result<Bson> {
        let name = fn_name(f);
        if f.over.is_some() {
            bail!("Window functions (OVER ...) are not supported");
        }
        if is_agg_name(&name) {
            bail!("Aggregate function {}() is not allowed here (it can be used in SELECT, HAVING and ORDER BY of a grouped query)", name.to_uppercase());
        }
        let (args, _, _) = fn_arg_list(f)?;
        let raw = arg_exprs(args)?;
        let mut exprs: Vec<&Expr> = vec![];
        for a in &raw {
            match a {
                FunctionArgExpr::Expr(x) => exprs.push(x),
                _ => bail!("{}(*) is not valid", name.to_uppercase()),
            }
        }
        let n = exprs.len();
        let need = |lo: usize, hi: usize| -> Result<()> {
            if n < lo || n > hi {
                bail!("{}() takes {} argument(s), got {}", name.to_uppercase(), if lo == hi { lo.to_string() } else { format!("{lo}-{hi}") }, n)
            }
            Ok(())
        };
        // dates written as literals
        if matches!(name.as_str(), "date" | "isodate" | "datetime" | "to_date") && n == 1 {
            if let Some(t) = str_literal(exprs[0]) {
                return match parse_date(t) {
                    Some(d) => Ok(Bson::DateTime(d)),
                    None => bail!("Invalid date '{t}' (expected YYYY-MM-DD[ HH:MM:SS])"),
                };
            }
        }
        if matches!(name.as_str(), "date_add" | "date_sub" | "adddate" | "subdate") && n == 2 {
            if let Expr::Interval(iv) = unnest(exprs[1]) {
                let start = self.expr(exprs[0])?;
                return self.date_shift(start, iv, matches!(name.as_str(), "date_sub" | "subdate"));
            }
        }
        if matches!(name.as_str(), "array_find" | "array_filter" | "array_any" | "array_all") {
            if n < 2 {
                bail!("{}() takes at least 2 arguments", name.to_uppercase());
            }
            match name.as_str() {
                "array_find" | "array_filter" => {
                    if name == "array_find" && n != 3 && n != 4 {
                        bail!("ARRAY_FIND() takes 3 arguments, or 4 with a member name");
                    }
                    if name == "array_filter" && n != 3 {
                        bail!("ARRAY_FILTER() takes exactly 3 arguments");
                    }
                    let _parts = ident_parts(unnest(exprs[0]))
                        .ok_or_else(|| anyhow!("ARRAY function first argument must be a column (array field)"))?;
                    let key = str_literal(exprs[1])
                        .ok_or_else(|| anyhow!("ARRAY_FIND/ARRAY_FILTER key must be a string literal"))?;
                    let arr = self.expr(exprs[0])?;
                    let value = self.expr(exprs[2])?;
                    let cond_doc = d1("$eq", Bson::Array(vec![Bson::String(format!("$$this.{key}")), value]));
                    let safe_arr = dn("$cond", vec![d1("$isArray", arr.clone()), arr, Bson::Array(vec![])]);
                    let mut filter_doc = Document::new();
                    filter_doc.insert("input", safe_arr);
                    filter_doc.insert("cond", cond_doc);
                    if name == "array_filter" {
                        return Ok(d1("$filter", Bson::Document(filter_doc)));
                    }
                    let elem = dn("$arrayElemAt", vec![d1("$filter", Bson::Document(filter_doc)), Bson::Int32(0)]);
                    let member = if n == 4 {
                        Some(str_literal(exprs[3]).ok_or_else(|| anyhow!("ARRAY_FIND fourth argument must be a string literal member name"))?)
                    } else { None };
                    let out = match member {
                        Some(m) => dn("$ifNull", vec![Bson::String(format!("$$m.{m}")), Bson::Null]),
                        None => dn("$ifNull", vec![Bson::String("$$m".to_string()), Bson::Null]),
                    };
                    let mut let_doc = Document::new();
                    let mut vars = Document::new();
                    vars.insert("m", elem);
                    let_doc.insert("vars", Bson::Document(vars));
                    let_doc.insert("in", out);
                    return Ok(d1("$let", Bson::Document(let_doc)));
                }
                "array_any" | "array_all" => {
                    if n != 2 {
                        bail!("{}() takes exactly 2 arguments", name.to_uppercase());
                    }
                    let _parts = ident_parts(unnest(exprs[0]))
                        .ok_or_else(|| anyhow!("ARRAY_ANY/ARRAY_ALL first argument must be a column (array field)"))?;
                    let arr = self.expr(exprs[0])?;
                    let old_mode = std::mem::replace(&mut self.mode, Mode::Element);
                    let old_scope = self.element_scope;
                    self.element_scope = true;
                    let pred = self.expr(exprs[1]);
                    self.element_scope = old_scope;
                    self.mode = old_mode;
                    let pred = pred?;
                    let safe_arr = dn("$cond", vec![d1("$isArray", arr.clone()), arr.clone(), Bson::Array(vec![])]);
                    let mut filter_doc = Document::new();
                    filter_doc.insert("input", safe_arr.clone());
                    filter_doc.insert("cond", pred.clone());
                    let size = d1("$size", d1("$filter", Bson::Document(filter_doc)));
                    let r = dn("$gt", vec![size, Bson::Int32(0)]);
                    if name == "array_all" {
                        let mut fail_filter = Document::new();
                        fail_filter.insert("input", safe_arr.clone());
                        fail_filter.insert("cond", dn("$not", vec![pred.clone()]));
                        let no_failures = dn("$eq", vec![d1("$size", d1("$filter", Bson::Document(fail_filter))), Bson::Int32(0)]);
                        return Ok(dn("$and", vec![d1("$isArray", arr.clone()), no_failures]));
                    }
                    return Ok(r);
                }
                _ => unreachable!(),
            }
        }
        let mut a: Vec<Bson> = vec![];
        for x in &exprs {
            a.push(self.expr(x)?);
        }
        let one = |op: &str, a: &mut Vec<Bson>| -> Bson { d1(op, a.remove(0)) };
        Ok(match name.as_str() {
            "coalesce" | "ifnull" | "nvl" => {
                if n == 0 {
                    bail!("{}() needs arguments", name.to_uppercase());
                }
                let mut it = a.into_iter().rev();
                let mut acc = it.next().unwrap();
                for x in it {
                    acc = dn("$ifNull", vec![x, acc]);
                }
                acc
            }
            "nullif" => {
                need(2, 2)?;
                dn("$cond", vec![dn("$eq", vec![a[0].clone(), a[1].clone()]), Bson::Null, a[0].clone()])
            }
            "if" | "iif" => {
                need(3, 3)?;
                dn("$cond", a)
            }
            "concat" => dn("$concat", a),
            "concat_ws" => {
                if n < 2 {
                    bail!("CONCAT_WS() needs a separator and at least one value");
                }
                let sep = a.remove(0);
                let mut parts = vec![];
                for (i, x) in a.into_iter().enumerate() {
                    if i > 0 {
                        parts.push(sep.clone());
                    }
                    parts.push(x);
                }
                dn("$concat", parts)
            }
            "upper" | "ucase" => {
                need(1, 1)?;
                one("$toUpper", &mut a)
            }
            "lower" | "lcase" => {
                need(1, 1)?;
                one("$toLower", &mut a)
            }
            "length" | "octet_length" => {
                need(1, 1)?;
                one("$strLenBytes", &mut a)
            }
            "char_length" | "character_length" | "len" => {
                need(1, 1)?;
                one("$strLenCP", &mut a)
            }
            "trim" | "ltrim" | "rtrim" => {
                need(1, 2)?;
                let mut m = Document::new();
                m.insert("input", a[0].clone());
                if n == 2 {
                    m.insert("chars", a[1].clone());
                }
                d1(
                    match name.as_str() {
                        "trim" => "$trim",
                        "ltrim" => "$ltrim",
                        _ => "$rtrim",
                    },
                    Bson::Document(m),
                )
            }
            "substr" | "substring" | "mid" => {
                need(2, 3)?;
                let len = if n == 3 { Some(a[2].clone()) } else { None };
                substr(a[0].clone(), a[1].clone(), len)
            }
            "left" => {
                need(2, 2)?;
                dn("$substrCP", vec![a[0].clone(), Bson::Int32(0), a[1].clone()])
            }
            "right" => {
                need(2, 2)?;
                dn(
                    "$substrCP",
                    vec![
                        a[0].clone(),
                        dn("$max", vec![Bson::Int32(0), dn("$subtract", vec![d1("$strLenCP", a[0].clone()), a[1].clone()])]),
                        a[1].clone(),
                    ],
                )
            }
            "replace" => {
                need(3, 3)?;
                let mut m = Document::new();
                m.insert("input", a[0].clone());
                m.insert("find", a[1].clone());
                m.insert("replacement", a[2].clone());
                d1("$replaceAll", Bson::Document(m))
            }
            "abs" => {
                need(1, 1)?;
                one("$abs", &mut a)
            }
            "ceil" | "ceiling" => {
                need(1, 1)?;
                one("$ceil", &mut a)
            }
            "floor" => {
                need(1, 1)?;
                one("$floor", &mut a)
            }
            "sqrt" => {
                need(1, 1)?;
                one("$sqrt", &mut a)
            }
            "exp" => {
                need(1, 1)?;
                one("$exp", &mut a)
            }
            "ln" | "log" if n == 1 => one("$ln", &mut a),
            "log10" => {
                need(1, 1)?;
                one("$log10", &mut a)
            }
            "round" => {
                need(1, 2)?;
                if n == 1 {
                    a.push(Bson::Int32(0));
                }
                dn("$round", a)
            }
            "truncate" | "trunc" => {
                need(1, 2)?;
                if n == 1 {
                    a.push(Bson::Int32(0));
                }
                dn("$trunc", a)
            }
            "pow" | "power" => {
                need(2, 2)?;
                dn("$pow", a)
            }
            "mod" => {
                need(2, 2)?;
                dn("$mod", a)
            }
            "greatest" => dn("$max", a),
            "least" => dn("$min", a),
            "rand" => Bson::Document({
                let mut m = Document::new();
                m.insert("$rand", Bson::Document(Document::new()));
                m
            }),
            "year" | "month" | "dayofmonth" | "day" | "hour" | "minute" | "second" | "dayofweek"
            | "dayofyear" | "week" | "millisecond" => {
                need(1, 1)?;
                let op = match name.as_str() {
                    "year" => "$year",
                    "month" => "$month",
                    "dayofmonth" | "day" => "$dayOfMonth",
                    "hour" => "$hour",
                    "minute" => "$minute",
                    "second" => "$second",
                    "dayofweek" => "$dayOfWeek",
                    "dayofyear" => "$dayOfYear",
                    "week" => "$week",
                    _ => "$millisecond",
                };
                one(op, &mut a)
            }
            "quarter" => {
                need(1, 1)?;
                d1("$ceil", dn("$divide", vec![d1("$month", a.remove(0)), Bson::Int32(3)]))
            }
            "date" => {
                need(1, 1)?;
                let mut m = Document::new();
                m.insert("date", a.remove(0));
                m.insert("unit", "day");
                d1("$dateTrunc", Bson::Document(m))
            }
            "now" | "current_timestamp" | "sysdate" | "getdate" | "localtimestamp" => s("$$NOW"),
            "curdate" | "current_date" => {
                let mut m = Document::new();
                m.insert("date", "$$NOW");
                m.insert("unit", "day");
                d1("$dateTrunc", Bson::Document(m))
            }
            "date_format" => {
                need(2, 2)?;
                let fmt = str_literal(exprs[1])
                    .ok_or_else(|| anyhow!("DATE_FORMAT format must be a string literal"))?;
                let mut m = Document::new();
                m.insert("date", a[0].clone());
                m.insert("format", mysql_date_format(fmt)?);
                d1("$dateToString", Bson::Document(m))
            }
            "datediff" => {
                need(2, 2)?;
                let mut m = Document::new();
                m.insert("startDate", a[1].clone());
                m.insert("endDate", a[0].clone());
                m.insert("unit", "day");
                d1("$dateDiff", Bson::Document(m))
            }
            "size" | "array_length" | "cardinality" | "json_length" => {
                need(1, 1)?;
                let x = a.remove(0);
                dn("$cond", vec![d1("$isArray", x.clone()), d1("$size", x), Bson::Null])
            }
            "typeof" | "type" => {
                need(1, 1)?;
                one("$type", &mut a)
            }
            "objectid" | "oid" | "object_id" => {
                need(1, 1)?;
                one("$toObjectId", &mut a)
            }
            other => bail!("Unsupported function: {}()", other.to_uppercase()),
        })
    }

    // -----------------------------------------------------------------------
    // aggregates (post-group)
    // -----------------------------------------------------------------------

    fn post_intercept(&mut self, e: &Expr) -> Result<Option<Bson>> {
        let key = e.to_string();
        if let Some(i) = self
            .agg
            .as_ref()
            .and_then(|a| a.keys.iter().position(|(k, _)| *k == key))
        {
            return Ok(Some(Bson::String(format!("$_id.g{i}"))));
        }
        match e {
            Expr::Function(f) if is_agg_name(&fn_name(f)) && f.over.is_none() => {
                self.agg_ref(f).map(Some)
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                // MySQL-style: a non-grouped column yields an arbitrary value of the group
                let ck = format!("first:{key}");
                if let Some(i) = self.agg.as_ref().and_then(|a| a.idx.get(&ck).copied()) {
                    return Ok(Some(self.agg.as_ref().unwrap().accs[i].post.clone()));
                }
                let arg = self.expr_in(Mode::Plain, e)?;
                let post = self.add_acc(ck, d1("$first", arg), AccKind::Null, None);
                Ok(Some(post))
            }
            _ => Ok(None),
        }
    }

    fn add_acc(&mut self, key: String, spec: Bson, kind: AccKind, post: Option<Box<dyn Fn(Bson) -> Bson>>) -> Bson {
        let agg = self.agg.as_mut().expect("aggregate state");
        let i = agg.accs.len();
        let raw = Bson::String(format!("$a{i}"));
        let post = match post {
            Some(f) => f(raw),
            None => raw,
        };
        agg.accs.push(Acc { spec, post: post.clone(), kind });
        agg.idx.insert(key, i);
        post
    }

    fn agg_ref(&mut self, f: &Function) -> Result<Bson> {
        let name = fn_name(f);
        let key = f.to_string();
        if let Some(i) = self.agg.as_ref().and_then(|a| a.idx.get(&key).copied()) {
            return Ok(self.agg.as_ref().unwrap().accs[i].post.clone());
        }
        let (args, distinct, clauses) = fn_arg_list(f)?;
        let raw = arg_exprs(args)?;
        if f.filter.is_some() {
            bail!("FILTER (WHERE ...) on aggregates is not supported; use CASE inside the aggregate");
        }
        let first_expr = |what: &str| -> Result<&Expr> {
            match raw.first() {
                Some(FunctionArgExpr::Expr(x)) => Ok(x),
                _ => bail!("{} needs an expression argument", what),
            }
        };
        let filter_nonnull = |input: Bson| -> Bson {
            let mut m = Document::new();
            m.insert("input", input);
            m.insert("cond", dn("$gt", vec![s("$$this"), Bson::Null]));
            d1("$filter", Bson::Document(m))
        };
        match name.as_str() {
            "count" => {
                if raw.len() != 1 {
                    bail!("COUNT() takes exactly one argument (or *)");
                }
                match raw[0] {
                    FunctionArgExpr::Expr(x) => {
                        let is_const = matches!(unnest(x), Expr::Value(v) if !matches!(v.value, SqlValue::Null));
                        if is_const && !distinct {
                            return Ok(self.add_acc(key, d1("$sum", Bson::Int32(1)), AccKind::Count, None));
                        }
                        let v = self.expr_in(Mode::Plain, x)?;
                        if distinct {
                            Ok(self.add_acc(
                                key,
                                d1("$addToSet", v),
                                AccKind::Array,
                                Some(Box::new(move |raw| d1("$size", filter_nonnull(raw)))),
                            ))
                        } else {
                            let spec = d1(
                                "$sum",
                                dn("$cond", vec![dn("$gt", vec![v, Bson::Null]), Bson::Int32(1), Bson::Int32(0)]),
                            );
                            Ok(self.add_acc(key, spec, AccKind::Count, None))
                        }
                    }
                    _ => {
                        if distinct {
                            bail!("COUNT(DISTINCT *) is not valid");
                        }
                        Ok(self.add_acc(key, d1("$sum", Bson::Int32(1)), AccKind::Count, None))
                    }
                }
            }
            "sum" | "avg" | "min" | "max" | "stddev" | "stddev_pop" | "stddev_samp" | "std" => {
                let v = self.expr_in(Mode::Plain, first_expr(&name.to_uppercase())?)?;
                let op = match name.as_str() {
                    "sum" => "$sum",
                    "avg" => "$avg",
                    "min" => "$min",
                    "max" => "$max",
                    "stddev_samp" => "$stdDevSamp",
                    _ => "$stdDevPop",
                };
                if distinct && matches!(name.as_str(), "sum" | "avg") {
                    let op2 = op.to_string();
                    Ok(self.add_acc(
                        key,
                        d1("$addToSet", v),
                        AccKind::Array,
                        Some(Box::new(move |raw| d1(&op2, raw))),
                    ))
                } else {
                    Ok(self.add_acc(key, d1(op, v), AccKind::Null, None))
                }
            }
            "group_concat" | "string_agg" | "listagg" => {
                let v = self.expr_in(Mode::Plain, first_expr(&name.to_uppercase())?)?;
                let mut sep = ",".to_string();
                for c in clauses {
                    if let FunctionArgumentClause::Separator(sv) = c {
                        if let Some(t) = str_value(&sv.value) {
                            sep = t.to_string();
                        }
                    }
                }
                if raw.len() == 2 {
                    if let FunctionArgExpr::Expr(x) = raw[1] {
                        if let Some(t) = str_literal(x) {
                            sep = t.to_string();
                        }
                    }
                }
                let spec = if distinct { d1("$addToSet", v) } else { d1("$push", v) };
                Ok(self.add_acc(
                    key,
                    spec,
                    AccKind::Array,
                    Some(Box::new(move |raw| {
                        let vals = filter_nonnull(raw.clone());
                        let mut mapm = Document::new();
                        mapm.insert("input", vals);
                        mapm.insert("in", d1("$toString", s("$$this")));
                        let mapped = d1("$map", Bson::Document(mapm));
                        let mut red = Document::new();
                        red.insert("input", mapped);
                        red.insert("initialValue", "");
                        red.insert(
                            "in",
                            dn(
                                "$concat",
                                vec![
                                    s("$$value"),
                                    dn("$cond", vec![dn("$eq", vec![s("$$value"), Bson::String(String::new())]), Bson::String(String::new()), Bson::String(sep.clone())]),
                                    s("$$this"),
                                ],
                            ),
                        );
                        dn(
                            "$cond",
                            vec![
                                dn("$eq", vec![d1("$size", filter_nonnull(raw)), Bson::Int32(0)]),
                                Bson::Null,
                                d1("$reduce", Bson::Document(red)),
                            ],
                        )
                    })),
                ))
            }
            "array_agg" | "json_arrayagg" | "json_agg" | "collect_list" => {
                let v = self.expr_in(Mode::Plain, first_expr(&name.to_uppercase())?)?;
                let spec = if distinct { d1("$addToSet", v) } else { d1("$push", v) };
                Ok(self.add_acc(key, spec, AccKind::Array, None))
            }
            other => bail!("Unsupported aggregate: {}()", other.to_uppercase()),
        }
    }

    // -----------------------------------------------------------------------
    // query-language filters
    // -----------------------------------------------------------------------

    /// Translate a boolean SQL expression to a `$match` document.
    pub fn match_doc(&mut self, e: &Expr) -> Result<Document> {
        if self.alias_ok {
            // aliases only make sense as expressions
            return self.expr_match(e);
        }
        if self.mode == Mode::Post || matches!(self.mode, Mode::Lookup(_)) {
            return self.expr_match(e);
        }
        match e {
            Expr::Nested(x) => self.match_doc(x),
            Expr::BinaryOp { left, op: BinOp::And, right } => {
                let mut parts = vec![];
                for x in [left, right] {
                    parts.push(Bson::Document(self.match_doc(x)?));
                }
                let mut d = Document::new();
                d.insert("$and", Bson::Array(parts));
                Ok(d)
            }
            Expr::BinaryOp { left, op: BinOp::Or, right } => {
                let mut parts = vec![];
                for x in [left, right] {
                    parts.push(Bson::Document(self.match_doc(x)?));
                }
                let mut d = Document::new();
                d.insert("$or", Bson::Array(parts));
                Ok(d)
            }
            Expr::UnaryOp { op: UnOp::Not | UnOp::BangNot, expr } => {
                let inner = self.match_doc(expr)?;
                let mut d = Document::new();
                d.insert("$nor", Bson::Array(vec![Bson::Document(inner)]));
                Ok(d)
            }
            Expr::Function(f) if fn_name(f) == "array_any" => {
                let name = fn_name(f);
                let (args, _, _) = fn_arg_list(f)?;
                let raw = arg_exprs(args)?;
                if raw.len() != 2 {
                    bail!("{}() takes exactly 2 arguments", name.to_uppercase());
                }
                let exprs: Vec<&Expr> = raw.iter().map(|a| match a {
                    FunctionArgExpr::Expr(x) => Ok(x),
                    _ => bail!("{}(*) is not valid", name.to_uppercase()),
                }).collect::<Result<Vec<_>>>()?;
                let _parts = ident_parts(unnest(exprs[0]))
                    .ok_or_else(|| anyhow!("ARRAY_ANY/ARRAY_ALL first argument must be a column (array field)"))?;
                let array_path = self.query_path(exprs[0])?
                    .ok_or_else(|| anyhow!("ARRAY_ANY/ARRAY_ALL array field could not be resolved"))?;
                let old_mode = std::mem::replace(&mut self.mode, Mode::Bare);
                let old_scope = self.element_scope;
                self.element_scope = true;
                let elem_doc = match self.match_doc(exprs[1]) {
                    Ok(d) => d,
                    Err(e) => {
                        self.element_scope = old_scope;
                        self.mode = old_mode;
                        return Err(e);
                    }
                };
                self.element_scope = old_scope;
                self.mode = old_mode;
                let mut elem_match = Document::new();
                elem_match.insert("$elemMatch", Bson::Document(if name == "array_all" {
                    let mut neg = Document::new();
                    neg.insert("$nor", Bson::Array(vec![Bson::Document(elem_doc)]));
                    neg
                } else {
                    elem_doc
                }));
                let mut d = Document::new();
                d.insert(array_path, Bson::Document(elem_match));
                Ok(d)
            }
            Expr::BinaryOp { left, op, right }
                if matches!(
                    op,
                    BinOp::Eq | BinOp::NotEq | BinOp::Gt | BinOp::GtEq | BinOp::Lt | BinOp::LtEq
                ) =>
            {
                if is_null_lit(left) || is_null_lit(right) {
                    bail!("Comparing with NULL is never true in SQL. Use IS NULL / IS NOT NULL instead");
                }
                let sym = match op {
                    BinOp::Eq => "=",
                    BinOp::NotEq => "!=",
                    BinOp::Gt => ">",
                    BinOp::GtEq => ">=",
                    BinOp::Lt => "<",
                    _ => "<=",
                };
                
                if let (Some(p), Some(v)) = (self.query_path(left)?, const_variants(right)) {
                    return Ok(cmp_query(&p, sym, v));
                }
                if let (Some(p), Some(v)) = (self.query_path(right)?, const_variants(left)) {
                    return Ok(cmp_query(&p, mirror(sym), v));
                }
                self.expr_match(e)
            }
            Expr::IsNull(x) => match self.query_path(x)? {
                Some(p) => {
                    let mut d = Document::new();
                    d.insert(
                        "$or",
                        Bson::Array(vec![
                            Bson::Document(one_field(&p, Bson::Null)),
                            Bson::Document(one_field(&p, Bson::Array(vec![]))),
                        ]),
                    );
                    Ok(d)
                }
                None => self.expr_match(e),
            },
            Expr::IsNotNull(x) => match self.query_path(x)? {
                Some(p) => {
                    let mut d = Document::new();
                    d.insert(
                        "$and",
                        Bson::Array(vec![
                            Bson::Document(one_field(&p, d1("$ne", Bson::Null))),
                            Bson::Document(one_field(&p, d1("$ne", Bson::Array(vec![])))),
                        ]),
                    );
                    Ok(d)
                }
                None => self.expr_match(e),
            },
            Expr::IsTrue(x) => match self.query_path(x)? {
                Some(p) => Ok(one_field(&p, Bson::Boolean(true))),
                None => self.expr_match(e),
            },
            Expr::IsFalse(x) => match self.query_path(x)? {
                Some(p) => Ok(one_field(&p, Bson::Boolean(false))),
                None => self.expr_match(e),
            },
            Expr::In { expr, target: InTarget::List(list), negated, .. } => {
                let Some(p) = self.query_path(expr)? else { return self.expr_match(e) };
                let mut flat = vec![];
                for x in list {
                    if is_null_lit(x) {
                        continue;
                    }
                    match const_variants(x) {
                        Some(v) => flat.extend(v),
                        None => return self.expr_match(e),
                    }
                }
                let mut cond = Document::new();
                if *negated {
                    cond.insert("$nin", Bson::Array(flat));
                    cond.insert("$ne", Bson::Null);
                } else {
                    cond.insert("$in", Bson::Array(flat));
                }
                Ok(one_field(&p, Bson::Document(cond)))
            }
            Expr::Between { expr, negated, low, high } => {
                let Some(p) = self.query_path(expr)? else { return self.expr_match(e) };
                let (Some(lo), Some(hi)) = (const_variants(low), const_variants(high)) else {
                    return self.expr_match(e);
                };
                let mut alts = vec![];
                for l in &lo {
                    for h in &hi {
                        if bson_type_name(l) == bson_type_name(h) {
                            let mut c = Document::new();
                            c.insert("$gte", l.clone());
                            c.insert("$lte", h.clone());
                            alts.push(Bson::Document(one_field(&p, Bson::Document(c))));
                        }
                    }
                }
                if alts.is_empty() {
                    return self.expr_match(e);
                }
                let pos = if alts.len() == 1 {
                    match alts.pop().unwrap() {
                        Bson::Document(d) => d,
                        _ => unreachable!(),
                    }
                } else {
                    let mut d = Document::new();
                    d.insert("$or", Bson::Array(alts));
                    d
                };
                if *negated {
                    let mut d = Document::new();
                    d.insert("$nor", Bson::Array(vec![Bson::Document(pos)]));
                    Ok(d)
                } else {
                    Ok(pos)
                }
            }
            Expr::Like { negated, expr, pattern, escape_char, .. }
            | Expr::ILike { negated, expr, pattern, escape_char, .. } => {
                let (Some(p), Some(pat)) = (self.query_path(expr)?, str_literal(pattern)) else {
                    return self.expr_match(e);
                };
                let esc = escape_char
                    .as_deref()
                    .and_then(str_literal)
                    .and_then(|x| x.chars().next())
                    .unwrap_or('\\');
                let re = mk_regex(like_to_regex(pat, esc), "is");
                Ok(if *negated {
                    one_field(&p, d1("$not", re))
                } else {
                    one_field(&p, re)
                })
            }
            Expr::RLike { negated, expr, pattern, .. } => {
                let (Some(p), Some(pat)) = (self.query_path(expr)?, str_literal(pattern)) else {
                    return self.expr_match(e);
                };
                let re = mk_regex(pat.to_string(), "");
                Ok(if *negated {
                    one_field(&p, d1("$not", re))
                } else {
                    one_field(&p, re)
                })
            }
            Expr::Value(v) if matches!(v.value, SqlValue::Boolean(true)) => Ok(Document::new()),
            _ => self.expr_match(e),
        }
    }

    fn expr_match(&mut self, e: &Expr) -> Result<Document> {
        let x = self.expr(e)?;
        let mut d = Document::new();
        d.insert("$expr", x);
        Ok(d)
    }
}

fn one_field(path: &str, v: Bson) -> Document {
    let mut d = Document::new();
    d.insert(path, v);
    d
}

fn cmp_query(path: &str, op: &str, variants: Vec<Bson>) -> Document {
    let mop = match op {
        "=" => "",
        "!=" => "$ne",
        ">" => "$gt",
        ">=" => "$gte",
        "<" => "$lt",
        _ => "$lte",
    };
    if op == "!=" {
        // SQL: a != x is false for NULL, MongoDB's $ne would include null/missing.
        let mut c = Document::new();
        c.insert("$nin", Bson::Array(variants));
        c.insert("$ne", Bson::Null);
        return one_field(path, Bson::Document(c));
    }
    let single = |v: Bson| -> Document {
        if mop.is_empty() {
            one_field(path, v)
        } else {
            one_field(path, d1(mop, v))
        }
    };
    if variants.len() == 1 {
        return single(variants.into_iter().next().unwrap());
    }
    let mut d = Document::new();
    d.insert(
        "$or",
        Bson::Array(variants.into_iter().map(|v| Bson::Document(single(v))).collect()),
    );
    d
}

fn substr(x: Bson, from: Bson, len: Option<Bson>) -> Bson {
    let start = match &from {
        Bson::Int32(n) => Bson::Int32((n - 1).max(0)),
        other => dn("$max", vec![Bson::Int32(0), dn("$subtract", vec![other.clone(), Bson::Int32(1)])]),
    };
    dn("$substrCP", vec![x, start, len.unwrap_or(Bson::Int32(1 << 30))])
}

fn mysql_date_format(fmt: &str) -> Result<String> {
    let mut out = String::new();
    let mut it = fmt.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('Y') => out.push_str("%Y"),
            Some('m') => out.push_str("%m"),
            Some('d') => out.push_str("%d"),
            Some('H') => out.push_str("%H"),
            Some('i') => out.push_str("%M"),
            Some('s') | Some('S') => out.push_str("%S"),
            Some('f') => out.push_str("%L"),
            Some('j') => out.push_str("%j"),
            Some('u') | Some('v') => out.push_str("%V"),
            Some('%') => out.push_str("%%"),
            Some(o) => bail!("DATE_FORMAT: unsupported specifier %{o} (supported: %Y %m %d %H %i %s %f %j %u)"),
            None => bail!("DATE_FORMAT: dangling %"),
        }
    }
    Ok(out)
}

fn mirror(o: &str) -> &str {
    match o {
        ">" => "<",
        ">=" => "<=",
        "<" => ">",
        "<=" => ">=",
        x => x,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;

    fn parse_expr(sql: &str) -> Expr {
        let mut parser = Parser::new(&GenericDialect {}).try_with_sql(sql).unwrap();
        parser.parse_expr().unwrap()
    }

    fn translator(fields: &HashMap<String, HashSet<String>>) -> Tr<'_> {
        Tr::new(vec![("t".into(), "items".into())], fields)
    }

    #[test]
    fn null_expressions_include_empty_arrays() {
        let fields = HashMap::new();
        let mut tr = translator(&fields);
        let value = Bson::String("$value".into());

        assert_eq!(
            tr.expr(&parse_expr("value IS NULL")).unwrap(),
            is_null_expr(value.clone())
        );
        assert_eq!(
            tr.expr(&parse_expr("value IS NOT NULL")).unwrap(),
            is_not_null_expr(value)
        );
    }

    #[test]
    fn null_match_filters_include_and_exclude_empty_arrays() {
        let fields = HashMap::new();
        let mut tr = translator(&fields);
        let mut expected_is_null = Document::new();
        expected_is_null.insert(
            "$or",
            Bson::Array(vec![
                Bson::Document(one_field("value", Bson::Null)),
                Bson::Document(one_field("value", Bson::Array(vec![]))),
            ]),
        );

        let mut not_null = Document::new();
        not_null.insert("$ne", Bson::Null);
        let mut not_empty_array = Document::new();
        not_empty_array.insert("$ne", Bson::Array(vec![]));
        let mut expected_is_not_null = Document::new();
        expected_is_not_null.insert(
            "$and",
            Bson::Array(vec![
                Bson::Document(one_field("value", Bson::Document(not_null))),
                Bson::Document(one_field("value", Bson::Document(not_empty_array))),
            ]),
        );

        assert_eq!(
            tr.match_doc(&parse_expr("value IS NULL")).unwrap(),
            expected_is_null
        );
        assert_eq!(
            tr.match_doc(&parse_expr("value IS NOT NULL")).unwrap(),
            expected_is_not_null
        );
    }
}
