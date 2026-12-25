//! SELECT statement -> MongoDB aggregation pipeline.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use bson::{Bson, Document};
use sqlparser::ast::{
    BinaryOperator as BinOp, Distinct, Expr, GroupByExpr, Ident, JoinConstraint, JoinOperator,
    LimitClause, ObjectName, ObjectNamePart, OrderByKind, Query, Select, SelectItem,
    FunctionArg, FunctionArgExpr,
    SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor, Value as SqlValue,
};
use sqlparser::dialect::MySqlDialect;
use sqlparser::parser::Parser;

use crate::expr::{contains_agg, d1, dn, ident_parts, lit, proj_safe, split_and, unnest, AccKind, AggState, Mode, Tr};

pub enum OutCol {
    /// A computed/selected value stored under `key` in every result document.
    Expr { name: String, key: String },
    /// `*` or `alias.*`: `key` holds the whole (sub)document, expanded to columns afterwards.
    Star { alias: String, collection: String, key: String, qualify: bool },
}

pub struct Plan {
    pub collection: String,
    pub pipeline: Vec<Document>,
    pub columns: Vec<OutCol>,
    pub schema: HashSet<String>,
    /// For aggregate-only queries (no GROUP BY): SQL returns one row even for empty input.
    /// Run this on any non-empty collection to get that row.
    pub empty_row_pipeline: Option<Vec<Document>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum JoinKind {
    Base,
    Inner,
    Left,
    Right,
    Cross,
}

struct FromItem {
    alias: String,
    coll: String,
    kind: JoinKind,
    on: Option<Expr>,
    using: Vec<String>,
    unnest: Option<Expr>,
    derived_query: Option<Box<Query>>,
    derived_pipeline: Vec<Document>,
    schema: HashSet<String>,
    column_aliases: Vec<String>,
}

type CteMap = HashMap<String, (Box<Query>, Vec<String>)>;

enum Sel {
    Expr(Expr, Option<String>),
    Star(Option<String>),
}

// ---------------------------------------------------------------------------

pub fn parse_select(sql: &str) -> Result<Query> {
    let rewritten = rewrite_unnest(sql);
    let stmts = Parser::parse_sql(&MySqlDialect {}, &rewritten)
        .map_err(|e| anyhow!("{}", e.to_string().trim_start_matches("sql parser error: ")))?;
    if stmts.len() != 1 {
        bail!("Please run one statement at a time");
    }
    match stmts.into_iter().next().unwrap() {
        Statement::Query(q) => Ok(*q),
        other => {
            let kind = other.to_string();
            let word = kind.split_whitespace().next().unwrap_or("statement").to_uppercase();
            bail!("Only SELECT queries are supported (got {word}). This tool is read-only.")
        }
    }
}

fn select_of(q: &Query) -> Result<&Select> {
    match q.body.as_ref() {
        SetExpr::Select(s) => Ok(s.as_ref()),
        SetExpr::SetOperation { .. } => bail!("UNION / INTERSECT / EXCEPT are not supported"),
        _ => bail!("Only plain SELECT queries are supported"),
    }
}

/// Collections a query reads from (used to pre-load their field lists).
pub fn referenced_collections(q: &Query, cur_db: &str) -> Result<Vec<String>> {
    referenced_collections_inner(q, cur_db, &CteMap::new())
}

fn cte_scope(q: &Query, inherited: &CteMap) -> Result<CteMap> {
    let mut scope = inherited.clone();
    if let Some(with) = &q.with {
        if with.recursive {
            bail!("Recursive CTEs are not supported");
        }
        let mut declared = HashSet::new();
        for cte in &with.cte_tables {
            let name = cte.alias.name.value.to_lowercase();
            if !declared.insert(name.clone()) {
                bail!("CTE '{}' is declared more than once", cte.alias.name.value);
            }
            let columns = cte.alias.columns.iter().map(|c| c.name.value.clone()).collect();
            scope.insert(name, (cte.query.clone(), columns));
        }
    }
    Ok(scope)
}

fn referenced_collections_inner(q: &Query, cur_db: &str, inherited: &CteMap) -> Result<Vec<String>> {
    let ctes = cte_scope(q, inherited)?;
    let items = collect_from(select_of(q)?, cur_db, &ctes)?;
    let mut out = Vec::new();
    for item in items {
        if let Some(query) = item.derived_query {
            for coll in referenced_collections_inner(&query, cur_db, &ctes)? {
                if !out.contains(&coll) {
                    out.push(coll);
                }
            }
        } else if !item.coll.is_empty() && !out.contains(&item.coll) {
            out.push(item.coll);
        }
    }
    Ok(out)
}

fn last_ident(n: &ObjectName) -> Result<String> {
    match n.0.last() {
        Some(ObjectNamePart::Identifier(i)) => Ok(i.value.clone()),
        _ => bail!("Unsupported name: {n}"),
    }
}

fn rewrite_unnest(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(q) = quote {
            out.push(bytes[i] as char);
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if bytes[i] == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(bytes[i], b'\'' | b'"' | b'`') {
            quote = Some(bytes[i]);
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if i + 6 <= bytes.len() && sql[i..i + 6].eq_ignore_ascii_case("UNNEST") {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
            let after = i + 6;
            let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric() && bytes[after] != b'_';
            if before_ok && after_ok {
                let mut p = after;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() { p += 1; }
                if p < bytes.len() && bytes[p] == b'(' {
                    let mut depth = 0i32;
                    let mut end = None;
                    let mut inner_quote: Option<u8> = None;
                    let mut j = p;
                    while j < bytes.len() {
                        let b = bytes[j];
                        if let Some(q) = inner_quote {
                            if b == b'\\' && j + 1 < bytes.len() { j += 2; continue; }
                            if b == q { inner_quote = None; }
                        } else if matches!(b, b'\'' | b'"' | b'`') {
                            inner_quote = Some(b);
                        } else if b == b'(' {
                            depth += 1;
                        } else if b == b')' {
                            depth -= 1;
                            if depth == 0 { end = Some(j); break; }
                        }
                        j += 1;
                    }
                    if let Some(e) = end {
                        out.push_str("__sqlmongo_unnest__");
                        out.push_str(&sql[p..=e]);
                        i = e + 1;
                        continue;
                    }
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn table_of(f: &TableFactor, cur_db: &str, ctes: &CteMap) -> Result<(String, String, Option<Expr>, Option<Box<Query>>, Vec<String>)> {
    match f {
        TableFactor::Table { name, alias, args: None, .. } => {
            if name.0.len() > 2 {
                bail!("Unsupported table name: {name}");
            }
            if name.0.len() == 2 {
                let db = match &name.0[0] {
                    ObjectNamePart::Identifier(i) => i.value.clone(),
                    _ => bail!("Unsupported table name: {name}"),
                };
                if db != cur_db {
                    bail!("Cross-database queries are not supported ('{db}' is not the current database '{cur_db}'). Switch database in the toolbar or with USE {db}");
                }
            }
            let coll = last_ident(name)?;
            let table_alias = alias.as_ref().map(|a| a.name.value.clone()).unwrap_or_else(|| coll.clone());
            if let Some((query, columns)) = ctes.get(&coll.to_lowercase()) {
                let columns = alias.as_ref().filter(|a| !a.columns.is_empty())
                    .map(|a| a.columns.iter().map(|c| c.name.value.clone()).collect())
                    .unwrap_or_else(|| columns.clone());
                return Ok((table_alias, String::new(), None, Some(query.clone()), columns));
            }
            Ok((table_alias, coll, None, None, vec![]))
        }
        TableFactor::Table { name, alias, args: Some(args), .. } => {
            if last_ident(name)? != "__sqlmongo_unnest__" {
                bail!("Table-valued functions are not supported: {name}");
            }
            let alias = alias.as_ref().ok_or_else(|| anyhow!("UNNEST requires a table alias (e.g. AS c)"))?
                .name.value.clone();
            let arg = args.args.first().ok_or_else(|| anyhow!("UNNEST requires exactly one array expression"))?;
            let expr = match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e.clone(),
                _ => bail!("UNNEST requires a column or expression as its array"),
            };
            if args.args.len() != 1 {
                bail!("UNNEST requires exactly one array expression");
            }
            Ok((alias, String::new(), Some(expr), None, vec![]))
        }
        TableFactor::UNNEST { alias, array_exprs, .. } => {
            let alias = alias.as_ref().ok_or_else(|| anyhow!("UNNEST requires a table alias (e.g. AS c)"))?
                .name.value.clone();
            if array_exprs.len() != 1 {
                bail!("UNNEST requires exactly one array expression");
            }
            Ok((alias, String::new(), Some(array_exprs[0].clone()), None, vec![]))
        }
        TableFactor::Derived { lateral, subquery, alias, .. } => {
            if *lateral {
                bail!("LATERAL derived tables are not supported");
            }
            let alias = alias.as_ref().ok_or_else(|| anyhow!("A subquery in FROM requires an alias"))?;
            let columns = alias.columns.iter().map(|c| c.name.value.clone()).collect();
            Ok((alias.name.value.clone(), String::new(), None, Some(subquery.clone()), columns))
        }
        TableFactor::NestedJoin { .. } => {
            bail!("Parenthesized joins are not supported; write joins left to right")
        }
        other => bail!("Unsupported table expression: {other}"),
    }
}

fn constraint(c: &JoinConstraint) -> Result<(Option<Expr>, Vec<String>)> {
    match c {
        JoinConstraint::On(e) => Ok((Some(e.clone()), vec![])),
        JoinConstraint::Using(names) => {
            Ok((None, names.iter().map(last_ident).collect::<Result<Vec<_>>>()?))
        }
        JoinConstraint::None => Ok((None, vec![])),
        JoinConstraint::Natural => bail!("NATURAL JOIN is not supported; use JOIN ... ON"),
        JoinConstraint::UsingAlias(..) => bail!("JOIN ... USING (...) AS alias is not supported"),
    }
}

fn collect_from(sel: &Select, cur_db: &str, ctes: &CteMap) -> Result<Vec<FromItem>> {
    let mut items: Vec<FromItem> = vec![];
    for twj in &sel.from {
        let (alias, coll, unnest, derived_query, columns) = table_of(&twj.relation, cur_db, ctes)?;
        let kind = if items.is_empty() { JoinKind::Base } else { JoinKind::Cross };
        items.push(FromItem { alias, coll, kind, on: None, using: vec![], unnest, derived_query, derived_pipeline: vec![], schema: HashSet::new(), column_aliases: columns });
        for j in &twj.joins {
            let (alias, coll, unnest, derived_query, columns) = table_of(&j.relation, cur_db, ctes)?;
            let (mut kind, c) = match &j.join_operator {
                JoinOperator::Join(c) | JoinOperator::Inner(c) | JoinOperator::StraightJoin(c) => {
                    (JoinKind::Inner, c)
                }
                JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => (JoinKind::Left, c),
                JoinOperator::Right(c) | JoinOperator::RightOuter(c) => (JoinKind::Right, c),
                JoinOperator::CrossJoin(c) => (JoinKind::Cross, c),
                JoinOperator::FullOuter(_) => bail!("FULL OUTER JOIN is not supported (MongoDB $lookup has no equivalent); use LEFT JOIN"),
                _ => bail!("Unsupported join type"),
            };
            let (on, using) = constraint(c)?;
            if kind == JoinKind::Inner && on.is_none() && using.is_empty() {
                kind = JoinKind::Cross;
            }
            if kind == JoinKind::Cross && (on.is_some() || !using.is_empty()) {
                kind = JoinKind::Inner;
            }
            items.push(FromItem { alias, coll, kind, on, using, unnest, derived_query, derived_pipeline: vec![], schema: HashSet::new(), column_aliases: columns });
        }
    }
    Ok(items)
}

fn int_expr(e: &Expr) -> Result<i64> {
    if let Expr::Value(v) = e {
        if let SqlValue::Number(n, _) = &v.value {
            if let Ok(i) = n.parse::<i64>() {
                if i >= 0 {
                    return Ok(i);
                }
            }
        }
    }
    bail!("LIMIT / OFFSET must be non-negative integers, got: {e}")
}

fn and_docs(mut docs: Vec<Document>) -> Document {
    docs.retain(|d| !d.is_empty());
    match docs.len() {
        0 => Document::new(),
        1 => docs.pop().unwrap(),
        _ => {
            let mut d = Document::new();
            d.insert("$and", Bson::Array(docs.into_iter().map(Bson::Document).collect()));
            d
        }
    }
}

fn stage(name: &str, v: Bson) -> Document {
    let mut d = Document::new();
    d.insert(name, v);
    d
}

fn is_field_ref(b: &Bson) -> Option<&str> {
    match b {
        Bson::String(s) if s.starts_with('$') && !s.starts_with("$$") => Some(&s[1..]),
        _ => None,
    }
}

fn eq_expr(l: Vec<String>, r: Vec<String>) -> Expr {
    let mk = |v: Vec<String>| Expr::CompoundIdentifier(v.into_iter().map(Ident::new).collect());
    Expr::BinaryOp { left: Box::new(mk(l)), op: BinOp::Eq, right: Box::new(mk(r)) }
}

fn join_cond(tr: &mut Tr, c: &Expr, new: &str) -> Result<Bson> {
    if let Expr::BinaryOp { left, op: BinOp::Eq, right } = unnest(c) {
        let lr = tr.alias_set(left)?;
        let rr = tr.alias_set(right)?;
        let l_new = !lr.is_empty() && lr.iter().all(|a| a == new);
        let r_new = !rr.is_empty() && rr.iter().all(|a| a == new);
        let l_out = !lr.is_empty() && !lr.contains(new);
        let r_out = !rr.is_empty() && !rr.contains(new);
        if (l_new && r_out) || (r_new && l_out) {
            let a = tr.expr(left)?;
            let b = tr.expr(right)?;
            // SQL: NULL never equals NULL, MongoDB: null == null
            let outer = if l_out { a.clone() } else { b.clone() };
            return Ok(dn("$and", vec![dn("$eq", vec![a, b]), dn("$gt", vec![outer, Bson::Null])]));
        }
    }
    tr.expr(c)
}

fn resolve_group_item(e: &Expr, sel: &[Sel]) -> Result<Expr> {
    match e {
        Expr::Value(v) => {
            if let SqlValue::Number(n, _) = &v.value {
                let k: usize = n.parse().map_err(|_| anyhow!("Bad GROUP BY position {n}"))?;
                return match sel.get(k.wrapping_sub(1)) {
                    Some(Sel::Expr(x, _)) => Ok(x.clone()),
                    _ => bail!("GROUP BY position {k} is not a column of the select list"),
                };
            }
        }
        Expr::Identifier(id) => {
            for s in sel {
                if let Sel::Expr(x, Some(a)) = s {
                    if a.eq_ignore_ascii_case(&id.value) && x.to_string() != e.to_string() {
                        return Ok(x.clone());
                    }
                }
            }
        }
        _ => {}
    }
    Ok(e.clone())
}

fn select_index_for(e: &Expr, sel: &[Sel]) -> Result<usize> {
    if let Expr::Value(v) = e {
        if let SqlValue::Number(n, _) = &v.value {
            let k: usize = n.parse().unwrap_or(0);
            if k >= 1 && k <= sel.len() {
                return Ok(k - 1);
            }
            bail!("ORDER BY position {n} is not in the select list");
        }
    }
    let text = e.to_string();
    for (i, s) in sel.iter().enumerate() {
        if let Sel::Expr(x, alias) = s {
            if x.to_string() == text || alias.as_deref().map(|a| matches!(e, Expr::Identifier(id) if id.value.eq_ignore_ascii_case(a))).unwrap_or(false) {
                return Ok(i);
            }
        }
    }
    bail!("With SELECT DISTINCT, ORDER BY expressions must appear in the select list: {e}")
}

// ---------------------------------------------------------------------------

pub fn plan(q: &Query, fields: &HashMap<String, HashSet<String>>, cur_db: &str) -> Result<Plan> {
    plan_inner(q, fields, cur_db, &CteMap::new())
}

fn expose_derived(plan: Plan, aliases: &[String], fields: &HashMap<String, HashSet<String>>) -> Result<(Vec<Document>, HashSet<String>)> {
    if plan.empty_row_pipeline.is_some() {
        bail!("Aggregate-only subqueries in FROM are not supported when the source may be empty");
    }
    let mut names = Vec::new();
    let mut star_inputs = Vec::new();
    let mut expr_fields = Document::new();
    for column in &plan.columns {
        match column {
            OutCol::Expr { name, key } => {
                names.push(name.clone());
                expr_fields.insert(name.clone(), format!("${key}"));
            }
            OutCol::Star { key, collection, .. } => {
                let schema = fields.get(collection).unwrap_or(&plan.schema);
                if schema.is_empty() {
                    bail!("Cannot determine columns for * in a derived table; list the columns explicitly");
                }
                for name in schema {
                    if name.contains('.') {
                        continue;
                    }
                    names.push(name.clone());
                    star_inputs.push(Bson::Document({
                        let mut d = Document::new();
                        d.insert(name.clone(), format!("${key}.{name}"));
                        d
                    }));
                }
            }
        }
    }
    if !aliases.is_empty() {
        if aliases.len() != names.len() {
            bail!("Derived-table column alias count ({}) does not match the selected column count ({})", aliases.len(), names.len());
        }
        let mut renamed = Document::new();
        for (old, new) in names.iter().zip(aliases) {
            if new.contains('.') {
                bail!("Column aliases in derived tables cannot contain dots: '{new}'");
            }
            let source = if let Some(value) = expr_fields.get(old) {
                value.clone()
            } else {
                star_inputs.iter().find_map(|b| b.as_document().and_then(|d| d.get(old)).cloned())
                    .ok_or_else(|| anyhow!("Cannot resolve derived-table column '{old}'"))?
            };
            renamed.insert(new, source);
        }
        names = aliases.to_vec();
        expr_fields = renamed;
        star_inputs.clear();
    }
    if names.iter().any(|n| n.contains('.')) {
        bail!("Columns with dotted output names in a derived table need an explicit simple alias");
    }
    let mut exposed = Vec::new();
    if !star_inputs.is_empty() {
        exposed.push(dn("$mergeObjects", star_inputs));
    }
    if !expr_fields.is_empty() {
        exposed.push(Bson::Document(expr_fields));
    }
    if exposed.is_empty() {
        bail!("Derived query must select at least one named column");
    }
    let new_root = if exposed.len() == 1 { exposed.pop().unwrap() } else { dn("$mergeObjects", exposed) };
    let mut pipeline = plan.pipeline;
    pipeline.push(stage("$replaceRoot", d1("newRoot", new_root)));
    Ok((pipeline, names.into_iter().collect()))
}

fn plan_inner(q: &Query, fields: &HashMap<String, HashSet<String>>, cur_db: &str, inherited_ctes: &CteMap) -> Result<Plan> {
    let ctes = cte_scope(q, inherited_ctes)?;
    let select = select_of(q)?;
    if q.fetch.is_some() {
        bail!("FETCH is not supported; use LIMIT");
    }
    if select.into.is_some() || !select.lateral_views.is_empty() || select.qualify.is_some() {
        bail!("Unsupported SELECT clause (INTO / LATERAL VIEW / QUALIFY)");
    }
    let distinct = match &select.distinct {
        None | Some(Distinct::All) => false,
        Some(Distinct::Distinct) => true,
        Some(Distinct::On(_)) => bail!("DISTINCT ON is not supported"),
    };

    // ---- FROM / JOIN -------------------------------------------------------
    let mut items = collect_from(select, cur_db, &ctes)?;
    if items.is_empty() {
        bail!("SELECT needs a FROM clause (a collection name)");
    }
    let mut local_fields = fields.clone();
    for item in &mut items {
        if let Some(query) = item.derived_query.take() {
            let nested = plan_inner(&query, fields, cur_db, &ctes)?;
            item.coll = nested.collection.clone();
            let (pipeline, schema) = expose_derived(nested, &item.column_aliases, fields)?;
            item.derived_pipeline = pipeline;
            item.schema = schema;
            let schema_key = format!("__derived_{}", item.alias);
            local_fields.insert(schema_key, item.schema.clone());
        }
    }
    if let Some(pos) = items.iter().position(|i| i.kind == JoinKind::Right) {
        if pos != 1 {
            bail!("RIGHT JOIN is only supported as the first join; rewrite it as a LEFT JOIN with the tables swapped");
        }
        let mut base = items.remove(0);
        let mut r = items.remove(0);
        base.kind = JoinKind::Left;
        base.on = r.on.take();
        base.using = std::mem::take(&mut r.using);
        r.kind = JoinKind::Base;
        items.insert(0, r);
        items.insert(1, base);
    }
    if items.iter().any(|i| i.kind == JoinKind::Right) {
        bail!("RIGHT JOIN is only supported as the first join; rewrite it as a LEFT JOIN with the tables swapped");
    }
    let mut seen = HashSet::new();
    for i in &items {
        if !seen.insert(i.alias.to_lowercase()) {
            bail!("Table alias '{}' is used twice: give each table in the query its own alias (e.g. FROM {} a JOIN {} b ...)", i.alias, i.coll, i.coll);
        }
    }

    let aliases: Vec<(String, String)> = items.iter().map(|i| {
        let collection = if i.schema.is_empty() {
            i.coll.clone()
        } else {
            format!("__derived_{}", i.alias)
        };
        (i.alias.clone(), collection)
    }).collect();
    let mut tr = Tr::new(aliases, &local_fields);
    let multi = tr.multi;
    let base_alias = items[0].alias.clone();

    // ---- WHERE: split into join conditions / pushed-down filter / post-join filter
    let mut conj: Vec<Expr> = vec![];
    if let Some(w) = &select.selection {
        split_and(w, &mut conj);
    }
    for c in &conj {
        if contains_agg(c) {
            bail!("Aggregate functions are not allowed in WHERE; use HAVING");
        }
    }
    let mut join_conds: Vec<Vec<Expr>> = vec![vec![]; items.len()];
    for i in 1..items.len() {
        if let Some(on) = &items[i].on {
            split_and(on, &mut join_conds[i]);
        }
        for col in &items[i].using {
            join_conds[i].push(eq_expr(
                vec![base_alias.clone(), col.clone()],
                vec![items[i].alias.clone(), col.clone()],
            ));
        }
        // comma joins / CROSS JOIN: pull "a.x = b.y" out of WHERE so it becomes the join condition
        if items[i].kind == JoinKind::Cross && join_conds[i].is_empty() {
            let allowed: HashSet<String> = items[..=i].iter().map(|x| x.alias.clone()).collect();
            let this = items[i].alias.clone();
            let taken = std::mem::take(&mut conj);
            for c in taken {
                let refs = tr.alias_set(&c)?;
                if refs.contains(&this) && refs.is_subset(&allowed) {
                    join_conds[i].push(c);
                } else {
                    conj.push(c);
                }
            }
            if !join_conds[i].is_empty() {
                items[i].kind = JoinKind::Inner;
            }
        }
    }
    let mut pre: Vec<Expr> = vec![];
    let mut post: Vec<Expr> = vec![];
    for c in conj {
        let refs = tr.alias_set(&c)?;
        if refs.iter().all(|a| *a == base_alias) {
            pre.push(c);
        } else {
            post.push(c);
        }
    }

    let mut stages: Vec<Document> = items[0].derived_pipeline.clone();
    if !pre.is_empty() {
        tr.mode = Mode::Bare;
        let mut docs = vec![];
        for c in &pre {
            let d = tr.match_doc(c);
            match d {
                Ok(d) => docs.push(d),
                Err(e) => {
                    tr.mode = Mode::Plain;
                    return Err(e);
                }
            }
        }
        tr.mode = Mode::Plain;
        let m = and_docs(docs);
        if !m.is_empty() {
            stages.push(stage("$match", Bson::Document(m)));
        }
    }
    if multi {
        let mut root = Document::new();
        root.insert(base_alias.clone(), "$$ROOT");
        stages.push(stage("$replaceRoot", d1("newRoot", Bson::Document(root))));
    }
    for i in 1..items.len() {
        let new = items[i].alias.clone();
        tr.lets.clear();
        if let Some(array_expr) = &items[i].unnest {
            tr.mode = Mode::Plain;
            let arr = tr.expr(array_expr)?;
            tr.mode = Mode::Plain;
            let path = is_field_ref(&arr)
                .ok_or_else(|| anyhow!("UNNEST array expression must resolve to a field path"))?;
            let mut normalize = Document::new();
            normalize.insert(
                path.to_string(),
                dn("$cond", vec![d1("$isArray", arr.clone()), arr.clone(), Bson::Array(vec![])]),
            );
            stages.push(stage("$addFields", Bson::Document(normalize)));
            let mut uw = Document::new();
            uw.insert("path", format!("${path}"));
            uw.insert("preserveNullAndEmptyArrays", items[i].kind == JoinKind::Left);
            stages.push(stage("$unwind", Bson::Document(uw)));
            let mut af = Document::new();
            af.insert(new.clone(), arr);
            stages.push(stage("$addFields", Bson::Document(af)));
            continue;
        }
        let mut local: Vec<Document> = vec![];
        let mut cross: Vec<Bson> = vec![];
        for c in &join_conds[i] {
            if contains_agg(c) {
                bail!("Aggregate functions are not allowed in JOIN conditions");
            }
            let refs = tr.alias_set(c)?;
            if refs.iter().all(|a| *a == new) {
                tr.mode = Mode::Bare;
                let d = tr.match_doc(c);
                tr.mode = Mode::Plain;
                local.push(d?);
            } else {
                tr.mode = Mode::Lookup(new.clone());
                let b = join_cond(&mut tr, c, &new);
                tr.mode = Mode::Plain;
                cross.push(b?);
            }
        }
        let mut pipeline: Vec<Bson> = items[i].derived_pipeline.iter().cloned().map(Bson::Document).collect();
        let mut conds: Vec<Document> = local;
        if !cross.is_empty() {
            let e = if cross.len() == 1 { cross.pop().unwrap() } else { dn("$and", cross) };
            conds.push(stage("$expr", e));
        }
        let m = and_docs(conds);
        if !m.is_empty() {
            pipeline.push(Bson::Document(stage("$match", Bson::Document(m))));
        }
        let mut lk = Document::new();
        lk.insert("from", items[i].coll.clone());
        if !tr.lets.is_empty() {
            let mut l = Document::new();
            for (n, p) in &tr.lets {
                l.insert(n.clone(), p.clone());
            }
            lk.insert("let", Bson::Document(l));
        }
        lk.insert("pipeline", Bson::Array(pipeline));
        lk.insert("as", new.clone());
        stages.push(stage("$lookup", Bson::Document(lk)));
        let mut uw = Document::new();
        uw.insert("path", format!("${new}"));
        uw.insert("preserveNullAndEmptyArrays", items[i].kind == JoinKind::Left);
        stages.push(stage("$unwind", Bson::Document(uw)));
    }
    tr.lets.clear();
    if !post.is_empty() {
        let mut docs = vec![];
        for c in &post {
            docs.push(tr.match_doc(c)?);
        }
        let m = and_docs(docs);
        if !m.is_empty() {
            stages.push(stage("$match", Bson::Document(m)));
        }
    }

    // ---- SELECT list ---------------------------------------------------------
    let mut sel: Vec<Sel> = vec![];
    for it in &select.projection {
        match it {
            SelectItem::UnnamedExpr(e) => sel.push(Sel::Expr(e.clone(), None)),
            SelectItem::ExprWithAlias { expr, alias } => {
                sel.push(Sel::Expr(expr.clone(), Some(alias.value.clone())))
            }
            SelectItem::Wildcard(_) => sel.push(Sel::Star(None)),
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(n), _) => {
                sel.push(Sel::Star(Some(last_ident(n)?)))
            }
            _ => bail!("Unsupported select item"),
        }
    }
    for s in &sel {
        if let Sel::Expr(e, Some(a)) = s {
            tr.select_aliases.insert(a.to_lowercase(), e.clone());
        }
    }

    let group_list: Vec<Expr> = match &select.group_by {
        GroupByExpr::All(_) => bail!("GROUP BY ALL is not supported"),
        GroupByExpr::Expressions(v, mods) => {
            if !mods.is_empty() {
                bail!("GROUP BY ... WITH ROLLUP/CUBE is not supported");
            }
            v.clone()
        }
    };
    let having = select.having.clone();
    let is_agg = !group_list.is_empty()
        || sel.iter().any(|s| matches!(s, Sel::Expr(e, _) if contains_agg(e)))
        || having.is_some();

    // ORDER BY
    let mut order: Vec<(Expr, i32)> = vec![];
    if let Some(ob) = &q.order_by {
        match &ob.kind {
            OrderByKind::All(_) => bail!("ORDER BY ALL is not supported"),
            OrderByKind::Expressions(v) => {
                for o in v {
                    let dir = match o.options.sort {
                        Some(sqlparser::ast::OrderBySort::Desc) => -1,
                        Some(sqlparser::ast::OrderBySort::Using(_)) => bail!("ORDER BY ... USING is not supported"),
                        _ => 1,
                    };
                    order.push((o.expr.clone(), dir));
                }
            }
        }
    }
    let (limit, offset) = match &q.limit_clause {
        None => (None, None),
        Some(LimitClause::LimitOffset { limit, offset, limit_by }) => {
            if !limit_by.is_empty() {
                bail!("LIMIT ... BY is not supported");
            }
            (
                limit.as_ref().map(int_expr).transpose()?,
                offset.as_ref().map(|o| int_expr(&o.value)).transpose()?,
            )
        }
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
            (Some(int_expr(limit)?), Some(int_expr(offset)?))
        }
    };

    let mut group_exprs: Vec<Expr> = vec![];
    if is_agg {
        if sel.iter().any(|s| matches!(s, Sel::Star(_))) {
            bail!("SELECT * cannot be combined with GROUP BY or aggregate functions; list the columns");
        }
        for g in &group_list {
            let r = resolve_group_item(g, &sel)?;
            if contains_agg(&r) {
                bail!("Aggregate functions are not allowed in GROUP BY");
            }
            group_exprs.push(r);
        }
        let mut st = AggState::default();
        tr.mode = Mode::Plain;
        for g in &group_exprs {
            let b = tr.expr(g)?;
            st.keys.push((g.to_string(), b));
        }
        tr.agg = Some(st);
        tr.mode = Mode::Post;
    }

    // output columns
    let mut columns: Vec<OutCol> = vec![];
    let mut project = Document::new();
    project.insert("_id", 0);
    let mut colinfo: Vec<Option<(String, String)>> = vec![]; // (alias, path) for plain column refs
    let mut k = 0usize;
    for s in &sel {
        match s {
            Sel::Star(which) => {
                let targets: Vec<(String, String)> = match which {
                    None => tr.aliases.clone(),
                    Some(n) => {
                        let a = tr
                            .aliases
                            .iter()
                            .find(|(a, _)| a.eq_ignore_ascii_case(n))
                            .cloned()
                            .ok_or_else(|| anyhow!("Unknown table '{n}' in {n}.*"))?;
                        vec![a]
                    }
                };
                for (alias, coll) in targets {
                    let key = format!("c{k}");
                    k += 1;
                    project.insert(key.clone(), if multi { format!("${alias}") } else { "$$ROOT".to_string() });
                    columns.push(OutCol::Star { alias, collection: coll, key, qualify: multi });
                    colinfo.push(None);
                }
            }
            Sel::Expr(e, alias) => {
                let v = tr.expr(e)?;
                let key = format!("c{k}");
                k += 1;
                project.insert(key.clone(), proj_safe(v));
                let (name, info) = match (alias, ident_parts(unnest(e))) {
                    (Some(a), _) => (a.clone(), None),
                    (None, Some(parts)) => {
                        let (al, path) = tr.resolve(&parts)?;
                        (path.clone(), Some((al, path)))
                    }
                    (None, None) => (e.to_string(), None),
                };
                columns.push(OutCol::Expr { name, key });
                colinfo.push(info);
            }
        }
    }
    // duplicate column names: qualify plain column references with their table alias
    {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for c in &columns {
            if let OutCol::Expr { name, .. } = c {
                *counts.entry(name.clone()).or_default() += 1;
            }
        }
        for (c, info) in columns.iter_mut().zip(colinfo.iter()) {
            if let (OutCol::Expr { name, .. }, Some((al, path))) = (c, info) {
                if counts.get(name.as_str()).copied().unwrap_or(0) > 1 && multi {
                    *name = format!("{al}.{path}");
                }
            }
        }
    }

    // HAVING
    let mut having_expr: Option<Bson> = None;
    if let Some(h) = &having {
        tr.alias_ok = true;
        let b = tr.expr(h);
        tr.alias_ok = false;
        having_expr = Some(b?);
    }

    // ORDER BY
    let mut sort_doc = Document::new();
    let mut add_fields = Document::new();
    if distinct {
        for (e, dir) in &order {
            let i = select_index_for(e, &sel)?;
            // map select index -> output key (stars may expand to several keys; only plain exprs sortable)
            let mut idx = 0usize;
            let mut key = None;
            for (si, s) in sel.iter().enumerate() {
                match s {
                    Sel::Star(_) => {
                        if si == i {
                            bail!("Cannot ORDER BY a * column with DISTINCT");
                        }
                        idx += if matches!(s, Sel::Star(None)) { tr.aliases.len() } else { 1 };
                    }
                    Sel::Expr(..) => {
                        if si == i {
                            key = Some(format!("c{idx}"));
                        }
                        idx += 1;
                    }
                }
            }
            sort_doc.insert(key.ok_or_else(|| anyhow!("Cannot resolve ORDER BY {e}"))?, *dir);
        }
    } else {
        let mut n = 0;
        for (e, dir) in &order {
            // ordinal => select item
            let target: Expr = match e {
                Expr::Value(v) if matches!(&v.value, SqlValue::Number(_, _)) => {
                    let i = select_index_for(e, &sel)?;
                    match &sel[i] {
                        Sel::Expr(x, _) => x.clone(),
                        Sel::Star(_) => bail!("Cannot ORDER BY the position of a * column"),
                    }
                }
                other => other.clone(),
            };
            tr.alias_ok = true;
            let b = tr.expr(&target);
            tr.alias_ok = false;
            let b = b?;
            if let Some(path) = is_field_ref(&b) {
                sort_doc.insert(path.to_string(), *dir);
            } else {
                let name = format!("__s{n}");
                n += 1;
                add_fields.insert(name.clone(), b);
                sort_doc.insert(name, *dir);
            }
        }
    }

    // ---- assemble tail --------------------------------------------------------
    let mut empty_row_pipeline = None;
    let mut skip_limit: Vec<Document> = vec![];
    if let Some(o) = offset {
        if o > 0 {
            skip_limit.push(stage("$skip", Bson::Int64(o)));
        }
    }
    if let Some(l) = limit {
        if l == 0 {
            skip_limit.push(stage("$match", Bson::Document(stage("$expr", lit(false)))));
        } else {
            skip_limit.push(stage("$limit", Bson::Int64(l)));
        }
    }

    if is_agg {
        let state = tr.agg.take().unwrap();
        let mut g = Document::new();
        if state.keys.is_empty() {
            g.insert("_id", Bson::Null);
        } else {
            let mut id = Document::new();
            for (i, (_, b)) in state.keys.iter().enumerate() {
                id.insert(format!("g{i}"), b.clone());
            }
            g.insert("_id", Bson::Document(id));
        }
        for (i, a) in state.accs.iter().enumerate() {
            g.insert(format!("a{i}"), a.spec.clone());
        }
        stages.push(stage("$group", Bson::Document(g)));
        if let Some(h) = &having_expr {
            stages.push(stage("$match", Bson::Document(stage("$expr", h.clone()))));
        }
        if group_exprs.is_empty() {
            let mut def = Document::new();
            def.insert("_id", Bson::Null);
            for (i, a) in state.accs.iter().enumerate() {
                def.insert(
                    format!("a{i}"),
                    match a.kind {
                        AccKind::Count => Bson::Int32(0),
                        AccKind::Array => Bson::Array(vec![]),
                        AccKind::Null => Bson::Null,
                    },
                );
            }
            let mut fb = vec![
                stage("$limit", Bson::Int32(1)),
                stage("$replaceRoot", d1("newRoot", lit(Bson::Document(def)))),
            ];
            if let Some(h) = &having_expr {
                fb.push(stage("$match", Bson::Document(stage("$expr", h.clone()))));
            }
            fb.extend(skip_limit.iter().cloned());
            fb.push(stage("$project", Bson::Document(project.clone())));
            empty_row_pipeline = Some(fb);
        }
    }

    if distinct {
        stages.push(stage("$project", Bson::Document(project)));
        stages.push(stage("$group", d1("_id", Bson::String("$$ROOT".into()))));
        stages.push(stage("$replaceRoot", d1("newRoot", Bson::String("$_id".into()))));
        if !sort_doc.is_empty() {
            stages.push(stage("$sort", Bson::Document(sort_doc)));
        }
        stages.extend(skip_limit);
    } else {
        if !add_fields.is_empty() {
            stages.push(stage("$addFields", Bson::Document(add_fields)));
        }
        if !sort_doc.is_empty() {
            stages.push(stage("$sort", Bson::Document(sort_doc)));
        }
        stages.extend(skip_limit);
        stages.push(stage("$project", Bson::Document(project)));
    }

    let mut schema = HashSet::new();
    for column in &columns {
        match column {
            OutCol::Expr { name, .. } => {
                schema.insert(name.clone());
            }
            OutCol::Star { collection, .. } => {
                if let Some(names) = local_fields.get(collection) {
                    schema.extend(names.iter().filter(|name| !name.contains('.')).cloned());
                }
            }
        }
    }
    Ok(Plan { collection: items[0].coll.clone(), pipeline: stages, columns, schema, empty_row_pipeline })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::to_json;

    fn array_fields() -> HashMap<String, HashSet<String>> {
        let mut f = HashMap::new();
        f.insert("users".into(), ["_id","name","companies","tags","projects"].iter().map(|x| x.to_string()).collect());
        f.insert("orders".into(), ["_id","user_id","status"].iter().map(|x| x.to_string()).collect());
        f.insert("campaigns".into(), ["_id","name","companyId"].iter().map(|x| x.to_string()).collect());
        f.insert("comapnies".into(), ["_id","name"].iter().map(|x| x.to_string()).collect());
        f.insert("v2messages".into(), ["_id","createdAt","meta"].iter().map(|x| x.to_string()).collect());
        f
    }

    #[test]
    fn array_feature_pipelines_are_generated() {
        let f = array_fields();
        let queries = [
            "SELECT name, ARRAY_FIND(companies,'name','Facebook','id') AS fb_id FROM users",
            "SELECT * FROM users WHERE ARRAY_ANY(companies, name = 'Facebook' AND id > 10)",
            "SELECT u.name, c.name AS company, c.id FROM users u CROSS JOIN UNNEST(u.companies) AS c WHERE c.name='Facebook'",
            "SELECT u.name, t FROM users u CROSS JOIN UNNEST(u.tags) AS t",
            "SELECT u.name, c.name, p.id FROM users u CROSS JOIN UNNEST(u.companies) AS c CROSS JOIN UNNEST(c.projects) AS p",
            "SELECT u.name, c.name AS company FROM users u LEFT JOIN UNNEST(u.companies) AS c",
        ];
        for sql in queries {
            let q = parse_select(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let p = plan(&q, &f, "t").unwrap_or_else(|e| panic!("{sql}: {e}"));
            println!("{sql}\n{}", serde_json::to_string_pretty(&p.pipeline.iter().map(|d| Bson::Document(d.clone()).into_relaxed_extjson()).collect::<Vec<_>>()).unwrap());
        }

        let find_sql = "SELECT name, ARRAY_FIND(companies,'name','Facebook','id') AS fb_id FROM users";
        let find = plan(&parse_select(find_sql).unwrap(), &f, "t").unwrap();
        assert_eq!(find.pipeline.len(), 1);
        assert!(find.pipeline[0].contains_key("$project"));
        let find_project = find.pipeline[0].get_document("$project").unwrap();
        assert_eq!(find_project.get_str("c0").unwrap(), "$name");
        assert!(find_project.get_document("c1").unwrap().contains_key("$let"));

        let any_sql = "SELECT u.name FROM users u WHERE ARRAY_ANY(companies, name = 'Facebook' AND id > 10)";
        let any = plan(&parse_select(any_sql).unwrap(), &f, "t").unwrap();
        assert_eq!(any.pipeline.len(), 2);
        assert_eq!(
            any.pipeline[0].get_document("$match").unwrap().get_document("companies").unwrap().get_document("$elemMatch").unwrap().contains_key("$and"),
            true
        );

        let left_sql = "SELECT u.name, c.name AS company FROM users u LEFT JOIN UNNEST(u.companies) AS c";
        let left = plan(&parse_select(left_sql).unwrap(), &f, "t").unwrap();
        assert_eq!(left.pipeline.len(), 5);
        assert_eq!(left.pipeline[2].get_document("$unwind").unwrap().get_bool("preserveNullAndEmptyArrays").unwrap(), true);
        assert_eq!(left.pipeline[3].get_document("$addFields").unwrap().get_str("c").unwrap(), "$u.companies");

        let scalar_sql = "SELECT u.name, t FROM users u CROSS JOIN UNNEST(u.tags) AS t";
        let scalar = plan(&parse_select(scalar_sql).unwrap(), &f, "t").unwrap();
        assert_eq!(scalar.pipeline[3].get_document("$addFields").unwrap().get_str("t").unwrap(), "$u.tags");
        assert_eq!(scalar.pipeline[4].get_document("$project").unwrap().get_str("c1").unwrap(), "$t");
    }

    #[test]
    fn derived_tables_and_ctes_run_as_nested_pipelines() {
        let f = array_fields();
        let derived_sql = "SELECT ck.name, c.name, c._id FROM campaigns c LEFT JOIN comapnies ck ON ck._id = c.companyId LEFT JOIN (SELECT meta.campaignLaunchData.campaignId AS campaignid FROM v2messages WHERE createdAt > '2026-12-23T00:00:00.141Z') sq ON sq.campaignid = c._id";
        let derived_query = parse_select(derived_sql).unwrap();
        assert_eq!(referenced_collections(&derived_query, "t").unwrap(), vec!["campaigns", "comapnies", "v2messages"]);
        let derived = plan(&derived_query, &f, "t").unwrap();
        assert_eq!(derived.collection, "campaigns");
        let lookup = derived.pipeline.iter()
            .filter_map(|stage| stage.get_document("$lookup").ok())
            .find(|lookup| lookup.get_str("from").ok() == Some("v2messages"))
            .unwrap();
        let lookup_pipeline = lookup.get_array("pipeline").unwrap();
        assert!(lookup_pipeline.iter().any(|stage| stage.as_document().unwrap().contains_key("$match")));
        assert!(lookup_pipeline.iter().any(|stage| stage.as_document().unwrap().contains_key("$replaceRoot")));

        let cte_sql = "WITH sq AS (SELECT meta.campaignLaunchData.campaignId AS campaignid FROM v2messages WHERE createdAt > '2026-12-23T00:00:00.141Z') SELECT c.name, sq.campaignid FROM campaigns c LEFT JOIN sq ON sq.campaignid = c._id";
        let cte_query = parse_select(cte_sql).unwrap();
        assert_eq!(referenced_collections(&cte_query, "t").unwrap(), vec!["campaigns", "v2messages"]);
        let cte = plan(&cte_query, &f, "t").unwrap();
        assert!(cte.pipeline.iter().any(|stage| {
            stage.get_document("$lookup").ok().is_some_and(|lookup| lookup.get_str("from").ok() == Some("v2messages"))
        }));

        let base_sql = "SELECT sq.campaignid FROM (SELECT meta.campaignLaunchData.campaignId AS id FROM v2messages) AS sq(campaignid)";
        let base = plan(&parse_select(base_sql).unwrap(), &f, "t").unwrap();
        assert_eq!(base.collection, "v2messages");
        assert!(base.pipeline.iter().any(|stage| stage.get_document("$replaceRoot").is_ok()));

        let star_sql = "SELECT sq.name FROM (SELECT * FROM campaigns) AS sq";
        let star = plan(&parse_select(star_sql).unwrap(), &f, "t").unwrap();
        assert_eq!(star.pipeline.last().unwrap().get_document("$project").unwrap().get_str("c0").unwrap(), "$name");

        let chained_cte = "WITH first_cte AS (SELECT _id FROM campaigns), second_cte AS (SELECT _id FROM first_cte) SELECT second_cte._id FROM second_cte";
        let chained_query = parse_select(chained_cte).unwrap();
        assert_eq!(referenced_collections(&chained_query, "t").unwrap(), vec!["campaigns"]);
        plan(&chained_query, &f, "t").unwrap();
    }

    /// Dev harness: reads /tmp/queries.json, writes /tmp/pipelines.json (used with mingo for semantic checks).
    #[test]
    fn dump_pipelines() {
        let Ok(txt) = std::fs::read_to_string("/tmp/queries.json") else { return };
        let qs: Vec<String> = serde_json::from_str(&txt).unwrap();
        let mut f: HashMap<String, HashSet<String>> = HashMap::new();
        let mut add = |c: &str, v: &[&str]| { f.insert(c.into(), v.iter().map(|s| s.to_string()).collect()); };
        add("users", &["_id", "name", "country", "age", "created_at", "address"]);
        add("orders", &["_id", "user_id", "total", "status", "created_at"]);
        add("items", &["_id", "order_id", "sku", "qty"]);
        let mut out = vec![];
        for sql in qs {
            let r = parse_select(&sql).and_then(|q| plan(&q, &f, "t"));
            out.push(match r {
                Ok(p) => serde_json::json!({
                    "sql": sql, "collection": p.collection,
                    "pipeline": p.pipeline.iter().map(|d| Bson::Document(d.clone()).into_relaxed_extjson()).collect::<Vec<_>>(),
                    "columns": p.columns.iter().map(|c| match c { OutCol::Expr{name,key} => serde_json::json!({"name":name,"key":key}), OutCol::Star{key,alias,..} => serde_json::json!({"star":alias,"key":key}) }).collect::<Vec<_>>(),
                    "empty": p.empty_row_pipeline.map(|v| v.iter().map(|d| Bson::Document(d.clone()).into_relaxed_extjson()).collect::<Vec<_>>()),
                }),
                Err(e) => serde_json::json!({"sql": sql, "error": e.to_string()}),
            });
        }
        let _ = to_json(&Bson::Null);
        std::fs::write("/tmp/pipelines.json", serde_json::to_string_pretty(&out).unwrap()).unwrap();
    }
}
