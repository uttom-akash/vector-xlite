use once_cell::sync::Lazy;
use rusqlite::Connection;
use regex::Regex;

use crate::error::VecXError;

/// Compile regexes once for performance and to avoid unwraps at runtime.
static RE_WITH_COLS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)insert\s+into\s+([^\s(]+)\s*\(([^)]*)\)\s*values\s*\(([^)]*)\)").unwrap()
});
static RE_NO_COLS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^insert\s+into\s+([^\s(]+)\s*values\s*\(([^)]*)\)").unwrap());
static RE_SELECT_FROM_NONGREEDY: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)SELECT\s+.*?\s+FROM").unwrap());
static RE_COLLECTION_NAME: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(?:table|into|from)\s+([a-zA-Z_][a-zA-Z0-9_]*)").unwrap());

/// Inject or replace `rowid` in an INSERT SQL string.
/// - If the statement lists columns and `rowid` is present, replace its corresponding value.
/// - If the statement lists columns and `rowid` is absent, inject it as the first column.
/// - If the statement has no column list, prepend the rowid value to VALUES.
///
/// This function is intentionally forgiving and returns the original SQL for unrecognized formats.
pub fn inject_rowid(sql: &str, rowid: u64) -> String {
    let rowid_str = rowid.to_string();

    if let Some(caps) = RE_WITH_COLS.captures(sql) {
        let table = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let columns = caps.get(2).map(|m| m.as_str()).unwrap_or("").trim();
        let values = caps.get(3).map(|m| m.as_str()).unwrap_or("").trim();

        let col_list: Vec<String> = columns.split(',').map(|s| s.trim().to_string()).collect();
        let mut val_list: Vec<String> = values.split(',').map(|s| s.trim().to_string()).collect();

        if let Some(idx) = col_list
            .iter()
            .position(|c| c.eq_ignore_ascii_case("rowid"))
        {
            // replace the corresponding value
            if idx < val_list.len() {
                val_list[idx] = rowid_str.clone();
            }
            format!(
                "INSERT INTO {} ({}) VALUES ({})",
                table,
                col_list.join(", "),
                val_list.join(", ")
            )
        } else {
            // inject rowid as first column & value
            format!(
                "INSERT INTO {} (rowid, {}) VALUES ({}, {})",
                table, columns, rowid_str, values
            )
        }
    } else if let Some(caps) = RE_NO_COLS.captures(sql) {
        let table = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let values = caps.get(2).map(|m| m.as_str()).unwrap_or("").trim();
        format!("INSERT INTO {} VALUES ({}, {})", table, rowid_str, values)
    } else {
        // Unrecognized, return original SQL
        sql.to_string()
    }
}

/// Replace the SELECT clause with a COUNT(*) selection.
pub fn replace_select_with_count(query: &str) -> String {
    RE_SELECT_FROM_NONGREEDY
        .replace(query, "SELECT count(*) FROM")
        .to_string()
}

/// Replace the SELECT clause with `SELECT rowid FROM`.
pub fn replace_select_with_row_ids(query: &str) -> String {
    RE_SELECT_FROM_NONGREEDY
        .replace(query, "SELECT rowid FROM")
        .to_string()
}

/// Name of the hidden column added to a payload search query so it can be joined
/// with the vector table on rowid. It is removed from search results.
pub const SEARCH_ROWID_ALIAS: &str = "__vx_rowid";

static RE_SELECT_LIST: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)^\s*SELECT\s+(.*?)\s+FROM\b").unwrap());
static RE_UNSUPPORTED_CLAUSE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?is)\b(GROUP\s+BY|HAVING|UNION|INTERSECT|EXCEPT|SELECT\s+DISTINCT)\b").unwrap()
});
static RE_AGGREGATE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(count|sum|avg|min|max|total|group_concat|string_agg)\s*\(").unwrap()
});

/// Words that can follow a table name in a FROM clause and are not an alias.
const NON_ALIAS_KEYWORDS: &[&str] = &[
    "where", "join", "inner", "left", "right", "full", "cross", "natural", "outer", "on",
    "using", "group", "order", "limit", "having", "window", "union", "intersect", "except",
    "indexed", "not", "offset",
];

/// Add `<table or alias>.rowid AS __vx_rowid` to the select list of a payload search query,
/// so the query can be joined with the vector table even when it does not select `rowid`
/// (e.g. `select name from person`, or `select *` where the primary key is named `id`).
///
/// Returns `InvalidQueryError` for queries whose rows cannot be mapped back to a single
/// row of the collection table: GROUP BY, HAVING, DISTINCT, aggregates, compound
/// selects (UNION/INTERSECT/EXCEPT), queries not starting with SELECT (e.g. CTEs), and
/// queries that do not read from the collection table.
///
/// Like the other helpers here this is regex based: it looks only at the first
/// `SELECT ... FROM`, so subqueries in the select list are not supported.
pub fn inject_hidden_rowid(query: &str, table: &str) -> Result<String, VecXError> {
    let invalid = |reason: &str| {
        VecXError::InvalidQueryError(format!(
            "payload_search_query must select rows of collection '{table}' so they can be matched \
             to vector ids; {reason}. Query: {query}"
        ))
    };

    let caps = RE_SELECT_LIST
        .captures(query)
        .ok_or_else(|| invalid("it must be of the form SELECT ... FROM ..."))?;

    if let Some(m) = RE_UNSUPPORTED_CLAUSE.find(query) {
        let clause = m.as_str().split_whitespace().collect::<Vec<_>>().join(" ");
        return Err(invalid(&format!("{} is not supported", clause.to_uppercase())));
    }

    let select_list = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    if RE_AGGREGATE.is_match(select_list) {
        return Err(invalid("aggregate functions are not supported"));
    }

    let re_table = Regex::new(&format!(
        r"(?i)\b(?:FROM|JOIN)\s+{}\b(?:\s+(?:AS\s+)?([A-Za-z_][A-Za-z0-9_]*))?",
        regex::escape(table)
    ))
    .map_err(|e| VecXError::Other(e.to_string()))?;

    let table_caps = re_table
        .captures(query)
        .ok_or_else(|| invalid(&format!("it does not read from table '{table}'")))?;

    let qualifier = match table_caps.get(1).map(|m| m.as_str()) {
        Some(alias) if !NON_ALIAS_KEYWORDS.contains(&alias.to_lowercase().as_str()) => alias,
        _ => table,
    };

    let select_end = caps.get(0).map_or(0, |m| m.end());
    Ok(format!(
        "SELECT {select_list}, {qualifier}.rowid AS {SEARCH_ROWID_ALIAS} FROM{rest}",
        rest = &query[select_end..]
    ))
}

/// Try to parse a collection/table name from SQL. Returns None if not found.
pub fn parse_collection_name(sql_opt: Option<&String>) -> Option<String> {
    sql_opt.and_then(|sql| {
        RE_COLLECTION_NAME
            .captures(sql)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_string())
    })
}

#[derive(Debug)]
struct ColumnInfo {
    name: String,
    col_type: Option<String>,
    not_null: bool,
    default_value: Option<String>,
    is_pk: bool,
}

/// Create an INSERT query that includes default values for NOT NULL columns.
///
/// Rules:
/// - If column has dflt_value → use it.
/// - If NOT NULL and no dflt_value → use a synthetic safe default based on type.
/// - Else → insert NULL.
///
/// Example output:
///   INSERT INTO story(title, rating, created_at)
///   VALUES(?1, COALESCE(?2, 0.0), datetime('now'));
pub fn generate_insert_with_defaults(
    conn: &Connection,
    table: &str,
) -> rusqlite::Result<String, VecXError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| {
        let name: String = row.get(1)?;
        let col_type: Option<String> = row.get(2)?;
        let not_null: i32 = row.get(3)?;
        let default_value: Option<String> = row.get(4)?;
        let is_pk: i32 = row.get(5)?;

        Ok(ColumnInfo {
            name,
            col_type,
            not_null: not_null != 0,
            default_value,
            is_pk: is_pk != 0,
        })
    })?;

    let mut columns = Vec::<String>::new();
    let mut values = Vec::<String>::new();
    let mut placeholder_index = 1;

    for col in rows {
        let col = col?;
        columns.push(col.name.clone());

        // Case 1: Column has DEFAULT value in schema
        if let Some(def) = col.default_value.clone() {
            values.push(def); // SQLite default expressions are already valid SQL
            continue;
        }

        // Case 2: NOT NULL but no default → choose safe type-based default
        if col.not_null {
            let fallback = match col
                .col_type
                .as_deref()
                .unwrap_or("")
                .to_uppercase()
                .as_str()
            {
                "TEXT" => "''",
                "INTEGER" => "0",
                "REAL" => "0.0",
                "BLOB" => "x''",
                _ => "''", // generic fallback
            };
            values.push(fallback.to_string());
            placeholder_index += 1;
            continue;
        }

        // Case 3: Column is pk
        if col.is_pk {
            values.push(format!("?{}", placeholder_index));
            placeholder_index += 1;
            continue;
        }

        // Case 4: Column allows NULL → use placeholder wrapped with NULL default
        values.push(format!("NULL"));
    }

    let query = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        columns.join(", "),
        values.join(", ")
    );

    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewritten(query: &str) -> String {
        inject_hidden_rowid(query, "person").unwrap()
    }

    #[test]
    fn inject_hidden_rowid_adds_column_to_named_select_list() {
        assert_eq!(
            rewritten("select name from person"),
            "SELECT name, person.rowid AS __vx_rowid FROM person"
        );
    }

    #[test]
    fn inject_hidden_rowid_adds_column_to_star_select() {
        assert_eq!(
            rewritten("select * from person where name = 'Bob'"),
            "SELECT *, person.rowid AS __vx_rowid FROM person where name = 'Bob'"
        );
    }

    #[test]
    fn inject_hidden_rowid_keeps_existing_rowid() {
        assert_eq!(
            rewritten("SELECT rowid, name FROM person ORDER BY name"),
            "SELECT rowid, name, person.rowid AS __vx_rowid FROM person ORDER BY name"
        );
    }

    #[test]
    fn inject_hidden_rowid_handles_multiline_lowercase() {
        assert_eq!(
            rewritten("  select\n  name,\n  age\nfrom\n  person\nwhere age > 3"),
            "SELECT name,\n  age, person.rowid AS __vx_rowid FROM\n  person\nwhere age > 3"
        );
    }

    #[test]
    fn inject_hidden_rowid_uses_table_alias() {
        assert_eq!(
            rewritten("select p.name from person as p where p.name = 'A'"),
            "SELECT p.name, p.rowid AS __vx_rowid FROM person as p where p.name = 'A'"
        );
        assert_eq!(
            rewritten("select p.name, c.city from person p join city c on c.id = p.city_id"),
            "SELECT p.name, c.city, p.rowid AS __vx_rowid FROM person p join city c on c.id = p.city_id"
        );
    }

    #[test]
    fn inject_hidden_rowid_ignores_keyword_after_table() {
        assert_eq!(
            rewritten("select name from person where name = 'A'"),
            "SELECT name, person.rowid AS __vx_rowid FROM person where name = 'A'"
        );
    }

    fn assert_invalid(query: &str) {
        match inject_hidden_rowid(query, "person") {
            Err(VecXError::InvalidQueryError(_)) => {}
            other => panic!("expected InvalidQueryError for {query:?}, got {other:?}"),
        }
    }

    #[test]
    fn inject_hidden_rowid_rejects_unmappable_queries() {
        assert_invalid("select name from person group by name");
        assert_invalid("select name from person where 1 having count(*) > 1");
        assert_invalid("select distinct name from person");
        assert_invalid("select name from person union select name from person");
        assert_invalid("select count(*) from person");
        assert_invalid("select max(age) as m from person");
        assert_invalid("with p as (select * from person) select * from p");
        assert_invalid("select name from city");
        assert_invalid("delete from person");
    }

    #[test]
    fn replace_select_with_count_works() {
        let got = replace_select_with_count("SELECT id, name FROM story WHERE rating > 4");
        assert_eq!(got, "SELECT count(*) FROM story WHERE rating > 4");
    }
}
