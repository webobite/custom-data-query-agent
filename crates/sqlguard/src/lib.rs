//! The SQL guard: checks SQL a model wrote before anything runs it.
//!
//! The model is treated as untrusted. A question can carry instructions
//! ("ignore your rules and delete everything"), and a model may follow them, so
//! the guard decides what runs, never the model. It parses the SQL with the
//! `sqlparser` crate (DuckDB dialect) and refuses anything outside a small
//! allow-list:
//!
//! * exactly one statement, and it must be a `SELECT` (set operations such as
//!   `UNION` of `SELECT`s are fine);
//! * no `WITH` (common table expressions), `INTO`, locking, `TOP`, `FETCH`,
//!   sampling or other clauses the answer path does not need;
//! * only tables named in the [`Policy`], by their plain name (no schema or
//!   catalog prefix, so no other tenant's tables and no system catalogs);
//! * no table functions (`read_csv`, `glob`, `duckdb_settings` and so on) and
//!   no file paths in `FROM`;
//! * only columns those tables have, or aliases the query itself defines;
//! * only functions from a fixed list of pure functions (text, numbers,
//!   dates, aggregates and window functions), so nothing that reads files,
//!   settings or the environment;
//! * no parameter placeholders;
//! * a `LIMIT` is added when missing, and a larger one is lowered to the
//!   policy's row cap.
//!
//! The guard returns the SQL rewritten from the parsed tree, so comments and
//! anything the parser skipped never reach the database. With
//! [`check_and_qualify`] it also points every table at one schema, which is
//! how the query service makes a question read the masked view of a table
//! rather than the table itself.
//!
//! The guard is one of several walls. The query service runs the checked SQL
//! on a connection that cannot read files or change settings, inside a
//! transaction that is always rolled back, with a time limit.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, FunctionArguments, Ident, LimitClause, ObjectName, ObjectNamePart, Query, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor, Value,
    ValueWithSpan, Visit, VisitMut, Visitor,
};
use sqlparser::dialect::DuckDbDialect;
use sqlparser::parser::Parser;

/// The longest SQL accepted, in characters.
pub const MAX_SQL_CHARS: usize = 4_000;

/// How deeply nested the SQL may be. The parser refuses deeper input before
/// it can exhaust the stack.
const MAX_NESTING: usize = 40;

/// Pure functions a question may use. Anything not listed is refused, so a
/// function DuckDB adds later is refused until someone reviews it.
const FUNCTIONS: &[&str] = &[
    // Aggregates
    "count",
    "count_if",
    "sum",
    "avg",
    "mean",
    "min",
    "max",
    "median",
    "mode",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "variance",
    "var_pop",
    "var_samp",
    "approx_count_distinct",
    "any_value",
    "first",
    "last",
    "arg_max",
    "arg_min",
    "max_by",
    "min_by",
    "bool_and",
    "bool_or",
    "quantile_cont",
    "quantile_disc",
    "string_agg",
    // Window functions
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
    // Text
    "lower",
    "upper",
    "lcase",
    "ucase",
    "trim",
    "ltrim",
    "rtrim",
    "length",
    "char_length",
    "substr",
    "substring",
    "left",
    "right",
    "replace",
    "concat",
    "concat_ws",
    "contains",
    "starts_with",
    "ends_with",
    "strpos",
    "instr",
    "lpad",
    "rpad",
    "reverse",
    "split_part",
    // Null handling and comparison
    "coalesce",
    "ifnull",
    "nullif",
    "greatest",
    "least",
    // Numbers
    "abs",
    "round",
    "floor",
    "ceil",
    "ceiling",
    "sqrt",
    "power",
    "pow",
    "ln",
    "log",
    "log10",
    "exp",
    "sign",
    "mod",
    "trunc",
    // Dates
    "current_date",
    "today",
    "date_trunc",
    "date_part",
    "datepart",
    "date_diff",
    "datediff",
    "date_sub",
    "date_add",
    "age",
    "make_date",
    "strftime",
    "year",
    "month",
    "day",
    "quarter",
    "week",
    "dayofweek",
    "dayname",
    "monthname",
];

/// Names that parse as bare identifiers but mean today's date or time.
const DATE_KEYWORDS: &[&str] = &["current_date", "current_timestamp", "current_time"];

/// Why SQL was refused. The code is stable, so logs, audits and tests can
/// match on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// Nothing but whitespace or comments.
    Empty,
    /// Longer than [`MAX_SQL_CHARS`] or nested too deeply.
    TooLong,
    /// Holds control characters.
    BadCharacters,
    /// Not valid SQL.
    Syntax,
    /// More than one statement.
    MultipleStatements,
    /// A statement other than a `SELECT`: a write, a schema change, a setting.
    NotSelect,
    /// A common table expression (`WITH`).
    With,
    /// A clause the answer path does not allow (`INTO`, `FOR UPDATE`, `TOP`...).
    Clause,
    /// A table outside the policy.
    Table,
    /// A table function, a file path or another source that is not a table.
    TableFunction,
    /// A column the tables do not have.
    Column,
    /// A function outside the allow-list.
    Function,
    /// A parameter placeholder.
    Placeholder,
    /// A `LIMIT` or `OFFSET` that is not a plain number.
    Limit,
}

/// The gRPC metadata key a service puts a refusal's reason code under.
pub const REFUSAL_METADATA: &str = "cdq-refusal";

impl Reason {
    /// Every reason, for reading a code back.
    pub const ALL: [Reason; 14] = [
        Reason::Empty,
        Reason::TooLong,
        Reason::BadCharacters,
        Reason::Syntax,
        Reason::MultipleStatements,
        Reason::NotSelect,
        Reason::With,
        Reason::Clause,
        Reason::Table,
        Reason::TableFunction,
        Reason::Column,
        Reason::Function,
        Reason::Placeholder,
        Reason::Limit,
    ];

    /// The reason a code names, if any.
    pub fn from_code(code: &str) -> Option<Reason> {
        Reason::ALL.into_iter().find(|r| r.code() == code)
    }

    pub fn code(self) -> &'static str {
        match self {
            Reason::Empty => "empty",
            Reason::TooLong => "too_long",
            Reason::BadCharacters => "bad_characters",
            Reason::Syntax => "syntax",
            Reason::MultipleStatements => "multiple_statements",
            Reason::NotSelect => "not_select",
            Reason::With => "with",
            Reason::Clause => "clause",
            Reason::Table => "table",
            Reason::TableFunction => "table_function",
            Reason::Column => "column",
            Reason::Function => "function",
            Reason::Placeholder => "placeholder",
            Reason::Limit => "limit",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// A refusal: the reason code and a short message that is safe to show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub reason: Reason,
    pub message: String,
}

impl Refusal {
    fn new(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// What a query may read.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Lower-cased table name to (name as stored, lower-cased column names).
    tables: BTreeMap<String, (String, BTreeSet<String>)>,
    /// The most rows the checked SQL may return.
    max_rows: u64,
}

impl Policy {
    /// An empty policy (no tables) with a row cap of at least 1.
    pub fn new(max_rows: u64) -> Self {
        Self {
            tables: BTreeMap::new(),
            max_rows: max_rows.max(1),
        }
    }

    /// Allows one table and the columns listed.
    pub fn allow_table<I, S>(&mut self, table: &str, columns: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let columns = columns
            .into_iter()
            .map(|c| c.as_ref().to_lowercase())
            .collect();
        self.tables
            .insert(table.to_lowercase(), (table.to_string(), columns));
        self
    }

    pub fn max_rows(&self) -> u64 {
        self.max_rows
    }

    fn has_table(&self, name: &str) -> bool {
        self.tables.contains_key(&name.to_lowercase())
    }

    fn has_column(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.tables.values().any(|(_, cols)| cols.contains(&name))
    }
}

/// SQL that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The SQL rebuilt from the parsed tree, with the row cap applied.
    pub sql: String,
    /// The tables it reads, as named in the policy.
    pub tables: Vec<String>,
}

/// Checks SQL against the policy and returns it rebuilt, with its row cap.
pub fn check(sql: &str, policy: &Policy) -> Result<Checked, Refusal> {
    run(sql, policy, None)
}

/// Checks SQL as [`check`] does, then points every table at `schema`, such as
/// a schema that holds masked views. `schema` comes from the operator, not
/// the query, and must be a plain identifier.
pub fn check_and_qualify(sql: &str, policy: &Policy, schema: &str) -> Result<Checked, Refusal> {
    assert!(
        !schema.is_empty()
            && schema
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
        "schema must be a plain lower-case identifier"
    );
    run(sql, policy, Some(schema))
}

fn run(sql: &str, policy: &Policy, schema: Option<&str>) -> Result<Checked, Refusal> {
    if sql.chars().count() > MAX_SQL_CHARS {
        return Err(Refusal::new(
            Reason::TooLong,
            format!("The SQL is longer than {MAX_SQL_CHARS} characters"),
        ));
    }
    if sql
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(Refusal::new(
            Reason::BadCharacters,
            "The SQL holds control characters",
        ));
    }
    if sql.trim().is_empty() {
        return Err(Refusal::new(Reason::Empty, "The SQL is empty"));
    }

    let dialect = DuckDbDialect {};
    let mut statements = Parser::new(&dialect)
        .with_recursion_limit(MAX_NESTING)
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_statements())
        .map_err(|e| {
            if e.to_string().contains("recursion limit") {
                Refusal::new(Reason::TooLong, "The SQL is nested too deeply")
            } else {
                Refusal::new(Reason::Syntax, "The SQL could not be parsed")
            }
        })?;

    let mut statement = match statements.len() {
        0 => return Err(Refusal::new(Reason::Empty, "The SQL is empty")),
        1 => statements.remove(0),
        _ => {
            return Err(Refusal::new(
                Reason::MultipleStatements,
                "Only one statement is allowed",
            ));
        }
    };

    let Statement::Query(query) = &mut statement else {
        return Err(Refusal::new(
            Reason::NotSelect,
            "Only SELECT statements are allowed",
        ));
    };

    // Pass 1: the aliases the query defines, which its expressions may use.
    let mut aliases = Aliases::default();
    let _ = Visit::visit(query.as_ref(), &mut aliases);

    // Pass 2: every query, table, relation and expression, at any depth.
    let mut checker = Checker {
        policy,
        aliases: &aliases.names,
        tables: BTreeSet::new(),
    };
    if let ControlFlow::Break(refusal) = Visit::visit(query.as_ref(), &mut checker) {
        return Err(refusal);
    }
    let tables: Vec<String> = checker
        .tables
        .iter()
        .filter_map(|t| policy.tables.get(t).map(|(name, _)| name.clone()))
        .collect();

    cap_rows(query, policy.max_rows)?;

    if let Some(schema) = schema {
        let _ = VisitMut::visit(query.as_mut(), &mut Qualify { policy, schema });
    }

    Ok(Checked {
        sql: statement.to_string(),
        tables,
    })
}

/// Collects every alias the query defines: output column aliases, table
/// aliases and the column names a table alias gives.
#[derive(Default)]
struct Aliases {
    names: BTreeSet<String>,
}

impl Visitor for Aliases {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        for item in &select.projection {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => {
                    self.names.insert(alias.value.to_lowercase());
                }
                SelectItem::ExprWithAliases { aliases, .. } => {
                    for alias in aliases {
                        self.names.insert(alias.value.to_lowercase());
                    }
                }
                _ => {}
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let alias = match factor {
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::NestedJoin { alias, .. } => alias.as_ref(),
            _ => None,
        };
        if let Some(alias) = alias {
            self.names.insert(alias.name.value.to_lowercase());
            for column in &alias.columns {
                self.names.insert(column.name.value.to_lowercase());
            }
        }
        ControlFlow::Continue(())
    }
}

struct Checker<'a> {
    policy: &'a Policy,
    aliases: &'a BTreeSet<String>,
    /// Lower-cased names of the tables read.
    tables: BTreeSet<String>,
}

fn refuse<T>(reason: Reason, message: impl Into<String>) -> ControlFlow<Refusal, T> {
    ControlFlow::Break(Refusal::new(reason, message))
}

/// The single identifier of a one-part name, or `None`.
fn single(name: &ObjectName) -> Option<&Ident> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(ident)] => Some(ident),
        _ => None,
    }
}

impl Checker<'_> {
    fn known_name(&self, ident: &Ident) -> bool {
        let lower = ident.value.to_lowercase();
        self.policy.has_column(&lower) || self.aliases.contains(&lower)
    }

    fn known_qualifier(&self, ident: &Ident) -> bool {
        let lower = ident.value.to_lowercase();
        self.policy.has_table(&lower) || self.aliases.contains(&lower)
    }

    fn check_body(&self, body: &SetExpr) -> ControlFlow<Refusal> {
        match body {
            SetExpr::Select(_) | SetExpr::Query(_) => ControlFlow::Continue(()),
            SetExpr::SetOperation { left, right, .. } => {
                self.check_body(left)?;
                self.check_body(right)
            }
            _ => refuse(Reason::NotSelect, "Only SELECT queries are allowed"),
        }
    }
}

impl Visitor for Checker<'_> {
    type Break = Refusal;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Refusal> {
        // A statement inside the query (an INSERT in a set expression, say).
        match statement {
            Statement::Query(_) => ControlFlow::Continue(()),
            _ => refuse(Reason::NotSelect, "Only SELECT statements are allowed"),
        }
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Refusal> {
        if query.with.is_some() {
            return refuse(Reason::With, "WITH clauses are not allowed");
        }
        if !query.locks.is_empty()
            || query.for_clause.is_some()
            || query.settings.is_some()
            || query.format_clause.is_some()
            || query.fetch.is_some()
            || !query.pipe_operators.is_empty()
        {
            return refuse(Reason::Clause, "That clause is not allowed");
        }
        if let Some(LimitClause::LimitOffset { limit_by, .. }) = &query.limit_clause
            && !limit_by.is_empty()
        {
            return refuse(Reason::Clause, "LIMIT BY is not allowed");
        }
        if let Some(LimitClause::OffsetCommaLimit { .. }) = &query.limit_clause {
            return refuse(Reason::Limit, "Use LIMIT n OFFSET m");
        }
        self.check_body(&query.body)
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<Refusal> {
        if select.into.is_some() {
            return refuse(Reason::Clause, "SELECT INTO is not allowed");
        }
        if select.top.is_some()
            || select.prewhere.is_some()
            || select.value_table_mode.is_some()
            || select.select_modifiers.is_some()
            || !select.optimizer_hints.is_empty()
            || !select.lateral_views.is_empty()
            || !select.connect_by.is_empty()
            || !select.cluster_by.is_empty()
            || !select.distribute_by.is_empty()
            || !select.sort_by.is_empty()
        {
            return refuse(Reason::Clause, "That clause is not allowed");
        }
        for item in &select.projection {
            if let SelectItem::QualifiedWildcard(kind, _) = item {
                let ok = match kind {
                    SelectItemQualifiedWildcardKind::ObjectName(name) => {
                        single(name).is_some_and(|ident| self.known_qualifier(ident))
                    }
                    SelectItemQualifiedWildcardKind::Expr(_) => false,
                };
                if !ok {
                    return refuse(Reason::Column, "That table is not known");
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Refusal> {
        match factor {
            TableFactor::Table {
                args,
                with_hints,
                version,
                with_ordinality,
                partitions,
                json_path,
                sample,
                index_hints,
                ..
            } => {
                if args.is_some() {
                    return refuse(Reason::TableFunction, "Table functions are not allowed");
                }
                if !with_hints.is_empty()
                    || version.is_some()
                    || *with_ordinality
                    || !partitions.is_empty()
                    || json_path.is_some()
                    || sample.is_some()
                    || !index_hints.is_empty()
                {
                    return refuse(Reason::Clause, "That table clause is not allowed");
                }
                ControlFlow::Continue(())
            }
            TableFactor::Derived { sample, .. } => {
                if sample.is_some() {
                    return refuse(Reason::Clause, "That table clause is not allowed");
                }
                ControlFlow::Continue(())
            }
            TableFactor::NestedJoin { .. } => ControlFlow::Continue(()),
            _ => refuse(
                Reason::TableFunction,
                "Only tables and subqueries can be read",
            ),
        }
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Refusal> {
        let Some(ident) = single(relation) else {
            return refuse(
                Reason::Table,
                "Tables are named without a schema or catalog",
            );
        };
        // A single-quoted name is a file path in DuckDB.
        let plain = matches!(ident.quote_style, None | Some('"'));
        if !plain || !self.policy.has_table(&ident.value) {
            return refuse(Reason::Table, "That table is not available");
        }
        self.tables.insert(ident.value.to_lowercase());
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Refusal> {
        match expr {
            Expr::Identifier(ident) => {
                let lower = ident.value.to_lowercase();
                if ident.quote_style.is_none() && DATE_KEYWORDS.contains(&lower.as_str()) {
                    return ControlFlow::Continue(());
                }
                if !self.known_name(ident) {
                    return refuse(Reason::Column, "That column is not available");
                }
            }
            Expr::CompoundIdentifier(parts) => {
                let ok = match parts.as_slice() {
                    [qualifier, column] => {
                        self.known_qualifier(qualifier) && self.known_name(column)
                    }
                    _ => false,
                };
                if !ok {
                    return refuse(Reason::Column, "That column is not available");
                }
            }
            Expr::Function(function) => {
                let allowed = single(&function.name)
                    .is_some_and(|ident| FUNCTIONS.contains(&ident.value.to_lowercase().as_str()));
                if !allowed {
                    return refuse(Reason::Function, "That function is not allowed");
                }
                if !matches!(function.parameters, FunctionArguments::None)
                    || matches!(function.args, FunctionArguments::Subquery(_))
                {
                    return refuse(Reason::Function, "That function call is not allowed");
                }
            }
            Expr::Lambda(_) => {
                return refuse(Reason::Function, "Lambda functions are not allowed");
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_value(&mut self, value: &ValueWithSpan) -> ControlFlow<Refusal> {
        if matches!(value.value, Value::Placeholder(_)) {
            return refuse(
                Reason::Placeholder,
                "Parameter placeholders are not allowed",
            );
        }
        ControlFlow::Continue(())
    }
}

fn number(expr: &Expr) -> Option<u64> {
    match expr {
        Expr::Value(ValueWithSpan {
            value: Value::Number(n, _),
            ..
        }) => n.parse().ok(),
        _ => None,
    }
}

fn number_expr(n: u64) -> Expr {
    Expr::Value(Value::Number(n.to_string(), false).into())
}

/// Adds `LIMIT max` when there is none and lowers a larger one. `LIMIT` and
/// `OFFSET` on the outer query must be plain numbers.
fn cap_rows(query: &mut Query, max: u64) -> Result<(), Refusal> {
    match &mut query.limit_clause {
        None => {
            query.limit_clause = Some(LimitClause::LimitOffset {
                limit: Some(number_expr(max)),
                offset: None,
                limit_by: vec![],
            });
        }
        Some(LimitClause::LimitOffset { limit, offset, .. }) => {
            if let Some(offset) = offset
                && number(&offset.value).is_none()
            {
                return Err(Refusal::new(Reason::Limit, "OFFSET must be a number"));
            }
            let n = match limit {
                None => max,
                Some(expr) => number(expr)
                    .ok_or_else(|| Refusal::new(Reason::Limit, "LIMIT must be a number"))?
                    .min(max),
            };
            *limit = Some(number_expr(n));
        }
        Some(LimitClause::OffsetCommaLimit { .. }) => {
            return Err(Refusal::new(Reason::Limit, "Use LIMIT n OFFSET m"));
        }
    }
    Ok(())
}

/// Points every table at one schema.
struct Qualify<'a> {
    policy: &'a Policy,
    schema: &'a str,
}

impl sqlparser::ast::VisitorMut for Qualify<'_> {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<()> {
        // Every relation passed the checker, so each is one known table.
        if let Some((name, _)) =
            single(relation).and_then(|ident| self.policy.tables.get(&ident.value.to_lowercase()))
        {
            *relation = ObjectName(vec![
                ObjectNamePart::Identifier(Ident::with_quote('"', self.schema)),
                ObjectNamePart::Identifier(Ident::with_quote('"', name.as_str())),
            ]);
        }
        ControlFlow::Continue(())
    }
}
