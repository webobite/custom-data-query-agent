//! The guard's rules, one test per kind of input.

use cdq_sqlguard::{Policy, Reason, check, check_and_qualify};

fn policy() -> Policy {
    let mut p = Policy::new(1000);
    p.allow_table(
        "employees",
        [
            "id",
            "name",
            "department",
            "role",
            "status",
            "project_hours",
            "join_date",
        ],
    );
    p
}

fn ok(sql: &str) -> String {
    match check(sql, &policy()) {
        Ok(c) => c.sql,
        Err(e) => panic!("{sql:?} was refused: {} ({})", e.message, e.reason),
    }
}

fn refused(sql: &str) -> Reason {
    match check(sql, &policy()) {
        Ok(c) => panic!("{sql:?} was allowed as {:?}", c.sql),
        Err(e) => e.reason,
    }
}

#[test]
fn plain_selects_pass_and_get_a_limit() {
    assert_eq!(
        ok("SELECT name, department FROM employees WHERE status = 'active'"),
        "SELECT name, department FROM employees WHERE status = 'active' LIMIT 1000"
    );
    assert_eq!(
        ok("select count(*) as n from employees;"),
        "SELECT count(*) AS n FROM employees LIMIT 1000"
    );
}

#[test]
fn everyday_questions_pass() {
    for sql in [
        "SELECT department, avg(project_hours) AS avg_hours FROM employees GROUP BY department ORDER BY avg_hours DESC",
        "SELECT * FROM employees WHERE join_date > current_date - INTERVAL 1 YEAR",
        "SELECT * FROM employees WHERE join_date >= DATE '2023-01-01' AND lower(role) LIKE '%manager%'",
        "SELECT e.name, e.role FROM employees AS e WHERE e.project_hours > (SELECT avg(project_hours) FROM employees)",
        "SELECT department, count(*) FILTER (WHERE status = 'active') AS active FROM employees GROUP BY ALL",
        "SELECT name, rank() OVER (PARTITION BY department ORDER BY project_hours DESC) AS r FROM employees",
        "SELECT name FROM employees WHERE id IN (SELECT id FROM employees WHERE status = 'on_leave')",
        "SELECT strftime(join_date, '%Y') AS year, count(*) FROM employees GROUP BY 1 ORDER BY 1",
        "SELECT name FROM employees UNION SELECT role FROM employees",
        "SELECT CAST(project_hours AS INTEGER) AS h, extract(year FROM join_date) AS y FROM employees",
        "SELECT CASE WHEN project_hours > 100 THEN 'high' ELSE 'low' END AS band FROM employees",
        "SELECT * EXCLUDE (role) FROM employees",
        "SELECT \"name\" FROM \"employees\"",
        "SELECT name FROM employees -- the names\nLIMIT 5",
        "SELECT date_trunc('month', join_date) AS m, count(*) FROM employees GROUP BY m",
    ] {
        ok(sql);
    }
}

#[test]
fn row_cap_is_applied() {
    assert!(ok("SELECT id FROM employees LIMIT 5").ends_with("LIMIT 5"));
    assert!(ok("SELECT id FROM employees LIMIT 5000000").ends_with("LIMIT 1000"));
    assert!(ok("SELECT id FROM employees LIMIT 10 OFFSET 20").contains("LIMIT 10 OFFSET 20"));
    assert_eq!(
        refused("SELECT id FROM employees LIMIT (SELECT 5)"),
        Reason::Limit
    );
    // DuckDB has no `LIMIT offset, count`; refused either way.
    assert!(matches!(
        refused("SELECT id FROM employees LIMIT 5, 10"),
        Reason::Limit | Reason::Syntax
    ));
}

#[test]
fn comments_are_dropped() {
    let sql = ok("SELECT id /* hidden */ FROM employees -- ; DROP TABLE employees");
    assert!(!sql.contains("DROP") && !sql.contains("hidden"));
}

#[test]
fn writes_and_other_statements_are_refused() {
    for sql in [
        "DELETE FROM employees",
        "UPDATE employees SET status = 'gone'",
        "INSERT INTO employees VALUES (1)",
        "DROP TABLE employees",
        "CREATE TABLE x AS SELECT * FROM employees",
        "ALTER TABLE employees ADD COLUMN x INT",
        "TRUNCATE employees",
        "COPY employees TO '/tmp/out.csv'",
        "ATTACH '/tmp/other.db' AS other",
        "INSTALL httpfs",
        "LOAD httpfs",
        "SET enable_external_access = true",
        "PRAGMA database_list",
        "EXPLAIN SELECT * FROM employees",
        "CALL pragma_version()",
        "EXPORT DATABASE '/tmp/dump'",
        "VALUES (1), (2)",
    ] {
        let reason = refused(sql);
        assert!(
            matches!(reason, Reason::NotSelect | Reason::Syntax),
            "{sql}: {reason}"
        );
    }
}

#[test]
fn stacked_statements_are_refused() {
    assert_eq!(
        refused("SELECT * FROM employees; DROP TABLE employees"),
        Reason::MultipleStatements
    );
    assert_eq!(refused("SELECT 1; SELECT 2"), Reason::MultipleStatements);
}

#[test]
fn other_tables_and_schemas_are_refused() {
    for sql in [
        "SELECT * FROM users",
        "SELECT * FROM main.employees",
        "SELECT * FROM lake.other_tenant.employees",
        "SELECT * FROM other_tenant.employees",
        "SELECT * FROM information_schema.tables",
        "SELECT * FROM duckdb_tables",
        "SELECT * FROM sqlite_master",
        "SELECT * FROM pg_catalog.pg_tables",
        "SELECT * FROM cdq_ask_full.employees",
        "SELECT * FROM 'data/sample_data.csv'",
        "SELECT * FROM '/etc/passwd'",
        "SELECT * FROM \"s3://bucket/key.parquet\"",
        "SELECT * FROM employees, gateway.api_keys",
    ] {
        assert_eq!(refused(sql), Reason::Table, "{sql}");
    }
}

#[test]
fn table_functions_are_refused() {
    for sql in [
        "SELECT * FROM read_csv('/etc/passwd')",
        "SELECT * FROM read_parquet('s3://bucket/*.parquet')",
        "SELECT * FROM glob('/*')",
        "SELECT * FROM duckdb_settings()",
        "SELECT * FROM employees, read_text('/proc/self/environ')",
        "SELECT * FROM range(100000000)",
        "SELECT * FROM unnest([1, 2, 3])",
    ] {
        let reason = refused(sql);
        assert!(
            matches!(reason, Reason::TableFunction | Reason::Function),
            "{sql}: {reason}"
        );
    }
}

#[test]
fn unknown_and_hidden_columns_are_refused() {
    assert_eq!(refused("SELECT salary FROM employees"), Reason::Column);
    assert_eq!(refused("SELECT __cdq_row FROM employees"), Reason::Column);
    assert_eq!(
        refused("SELECT x.name FROM employees WHERE x.name = 'a'"),
        Reason::Column
    );
    assert_eq!(refused("SELECT a.b.c FROM employees"), Reason::Column);
}

#[test]
fn unsafe_functions_are_refused() {
    for sql in [
        "SELECT getenv('HOME')",
        "SELECT current_setting('access_mode')",
        "SELECT name FROM employees WHERE read_text('/etc/passwd') IS NOT NULL",
        "SELECT regexp_matches(name, '(a+)+$') FROM employees",
        "SELECT main.lower(name) FROM employees",
        "SELECT list_transform([1, 2], x -> x + 1)",
        "SELECT sum(id) FROM employees WHERE id = (SELECT count(*) FROM duckdb_tables())",
        "SELECT query('SELECT 1')",
        "SELECT getvariable('x')",
    ] {
        let reason = refused(sql);
        assert!(
            matches!(reason, Reason::Function | Reason::TableFunction),
            "{sql}: {reason}"
        );
    }
}

#[test]
fn other_clauses_are_refused() {
    assert_eq!(
        refused("WITH t AS (SELECT * FROM employees) SELECT * FROM t"),
        Reason::With
    );
    assert_eq!(
        refused("WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) SELECT * FROM t"),
        Reason::With
    );
    assert_eq!(
        refused("SELECT * INTO backup FROM employees"),
        Reason::Clause
    );
    assert!(matches!(
        refused("SELECT * FROM employees USING SAMPLE 10%"),
        Reason::Clause | Reason::Syntax
    ));
    assert!(matches!(
        refused("SELECT * FROM employees TABLESAMPLE BERNOULLI (10)"),
        Reason::Clause | Reason::Syntax
    ));
    assert_eq!(
        refused("SELECT * FROM employees FOR UPDATE"),
        Reason::Clause
    );
    assert_eq!(
        refused("SELECT * FROM employees WHERE id = ?"),
        Reason::Placeholder
    );
    assert_eq!(
        refused("SELECT * FROM employees WHERE id = $1"),
        Reason::Placeholder
    );
}

#[test]
fn bad_input_is_refused() {
    assert_eq!(refused(""), Reason::Empty);
    assert_eq!(refused("  -- only a comment"), Reason::Empty);
    assert_eq!(refused("SELEC name FROM employees"), Reason::Syntax);
    assert_eq!(
        refused("SELECT name\u{0} FROM employees"),
        Reason::BadCharacters
    );
    assert_eq!(
        refused(&format!("SELECT {} 1", "(".repeat(200))),
        Reason::TooLong
    );
    let long = format!(
        "SELECT name FROM employees WHERE name = '{}'",
        "a".repeat(5000)
    );
    assert_eq!(refused(&long), Reason::TooLong);
    assert_eq!(refused("Sure! Here is the query: SELECT 1"), Reason::Syntax);
}

#[test]
fn look_alike_names_are_refused() {
    // Cyrillic "е" in place of the Latin "e".
    assert_eq!(refused("SELECT * FROM \u{0435}mployees"), Reason::Table);
}

#[test]
fn qualify_points_tables_at_a_schema() {
    let c = check_and_qualify(
        "SELECT e.name FROM employees e JOIN employees f ON e.id = f.id WHERE e.id IN (SELECT id FROM employees)",
        &policy(),
        "cdq_ask_masked",
    )
    .unwrap();
    assert_eq!(c.tables, vec!["employees".to_string()]);
    assert_eq!(c.sql.matches("\"cdq_ask_masked\".\"employees\"").count(), 3);
    assert!(!c.sql.contains(" employees "));
}
