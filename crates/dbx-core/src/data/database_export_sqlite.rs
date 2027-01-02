//! A SQLite table is more than its CREATE TABLE: indexes and triggers are statements of their own, and a virtual
//! table keeps what it holds in shadow tables, which creating it makes again.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use sqlparser::dialect::SQLiteDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::models::connection::DatabaseType;

static FULL_TEXT_TABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^\s*CREATE\s+VIRTUAL\s+TABLE\b.*?\bUSING\s+fts[345]\b").unwrap());
// Only module arguments define content storage. Quoted names, tokenizer specifications and
// comments can contain the same text as an option.
fn fts_option<'a>(tokens: &'a [Token], option: &str) -> Option<&'a str> {
    tokens.windows(4).find_map(|window| {
        let [Token::LParen | Token::Comma, Token::Word(name), Token::Eq, value] = window else {
            return None;
        };
        if !name.value.eq_ignore_ascii_case(option) {
            return None;
        }
        match value {
            Token::Word(word) => Some(word.value.as_str()),
            Token::SingleQuotedString(value) => Some(value.as_str()),
            _ => None,
        }
    })
}

#[derive(Debug, Default)]
pub(crate) struct SqliteExportSchema {
    shadow_tables: HashSet<String>,
    contentless_tables: HashSet<String>,
    /// An external content table may be shared by multiple FTS indexes.
    rowid_names: HashMap<String, Vec<String>>,
    /// Table or view and statement, in the order they were created: triggers of one event run in that order.
    indexes: Vec<(String, String)>,
    triggers: Vec<(String, String)>,
}

pub(crate) fn applies_to(database_type: DatabaseType) -> bool {
    matches!(
        database_type,
        DatabaseType::Sqlite | DatabaseType::Rqlite | DatabaseType::Turso | DatabaseType::CloudflareD1
    )
}

fn schema_name(schema: &str) -> &str {
    if schema.trim().is_empty() {
        "main"
    } else {
        schema
    }
}

/// Rows of `PRAGMA table_list`, which SQLite older than 3.37 answers with none.
pub(crate) const TABLE_LIST_SQL: &str = "PRAGMA table_list";

pub(crate) fn statements_sql(schema: &str) -> String {
    format!(
        "SELECT type, name, tbl_name, sql FROM \"{}\".sqlite_master WHERE sql IS NOT NULL ORDER BY rowid",
        schema_name(schema).replace('"', "\"\"")
    )
}

// SQLite compares names without regard to ASCII case.
fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

impl SqliteExportSchema {
    pub(crate) fn new(schema: &str, table_list: &[Vec<Value>], statements: &[Vec<Value>]) -> Result<Self, String> {
        let text = |row: &[Value], index: usize| row.get(index).and_then(Value::as_str).unwrap_or_default().to_string();
        let mut result = Self {
            // schema, name, type, ...
            shadow_tables: table_list
                .iter()
                .filter(|row| {
                    text(row, 0).eq_ignore_ascii_case(schema_name(schema))
                        && text(row, 2).eq_ignore_ascii_case("shadow")
                })
                .map(|row| key(&text(row, 1)))
                .collect(),
            ..Default::default()
        };
        for row in statements {
            let (kind, name, relation, sql) = (text(row, 0), text(row, 1), text(row, 2), text(row, 3));
            match kind.as_str() {
                "table" if FULL_TEXT_TABLE.is_match(&sql) => {
                    let mut tokens = Tokenizer::new(&SQLiteDialect {}, &sql)
                        .tokenize()
                        .map_err(|error| format!("Cannot read SQLite full-text options for {name}: {error}"))?;
                    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
                    match fts_option(&tokens, "content") {
                        Some("") => {
                            result.contentless_tables.insert(key(&name));
                            continue;
                        }
                        Some(content) => {
                            // FTS5 looks up the original rowid unless a named content column was supplied.
                            let rowid = key(fts_option(&tokens, "content_rowid").unwrap_or("rowid"));
                            if matches!(rowid.as_str(), "rowid" | "_rowid_" | "oid") {
                                result.rowid_names.entry(key(content)).or_default().push(rowid);
                            }
                        }
                        None => {}
                    }
                    result.rowid_names.entry(key(&name)).or_default().push("rowid".into());
                }
                "index" => result.indexes.push((key(&relation), sql)),
                "trigger" => result.triggers.push((key(&relation), sql)),
                _ => {}
            }
        }
        Ok(result)
    }

    pub(crate) fn is_shadow_table(&self, table: &str) -> bool {
        self.shadow_tables.contains(&key(table))
    }

    pub(crate) fn is_contentless(&self, table: &str) -> bool {
        self.contentless_tables.contains(&key(table))
    }

    pub(crate) fn implicit_rowid(&self, table: &str, columns: &[crate::types::ColumnInfo]) -> Option<&str> {
        // A declared column shadows that spelling of rowid and is already in the projection.
        self.rowid_names
            .get(&key(table))?
            .iter()
            .map(String::as_str)
            .find(|name| !columns.iter().any(|column| column.name.eq_ignore_ascii_case(name)))
    }

    pub(crate) fn indexes_of<'a>(&'a self, table: &str) -> impl Iterator<Item = String> + 'a {
        statements_of(&self.indexes, table)
    }

    pub(crate) fn triggers_of<'a>(&'a self, relation: &str) -> impl Iterator<Item = String> + 'a {
        statements_of(&self.triggers, relation)
    }
}

fn statements_of<'a>(statements: &'a [(String, String)], relation: &str) -> impl Iterator<Item = String> + 'a {
    let relation = key(relation);
    statements.iter().filter(move |(owner, _)| *owner == relation).map(|(_, sql)| format!("{sql};"))
}
