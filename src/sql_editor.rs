//! The query field of the `:@sql` studio: a small text editor with a real
//! cursor, plus the schema/table/column suggestions offered while typing.
//! No drawing and no database access here: `ui.rs` draws it and the studio
//! hands it the table list it already loaded for the tree.

use std::ops::Deref;

use crossterm::event::KeyEvent;

use crate::{
    sql::Engine,
    sql_studio::SqlSchemaTable,
    text_editor::{is_word, EditorKey, TextEditor},
};

/// Enough to scroll through; past this, typing one more letter is faster.
const MAX_SUGGESTIONS: usize = 50;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Suggestion {
    pub label: String,
    /// What it is, shown dimmed next to the label.
    pub detail: String,
    insert: String,
    /// A schema is only half a name: keep suggesting, now its tables.
    keep_open: bool,
}

#[derive(Default)]
pub struct QueryEditor {
    editor: TextEditor,
    pub suggestions: Vec<Suggestion>,
    pub selected: usize,
}

impl Deref for QueryEditor {
    type Target = TextEditor;

    fn deref(&self) -> &TextEditor {
        &self.editor
    }
}

impl QueryEditor {
    pub fn handle_key(&mut self, key: KeyEvent) -> EditorKey {
        self.editor.handle_key(key)
    }

    /// Replaces the text and leaves the cursor at the end.
    pub fn set(&mut self, text: String) {
        self.editor.set(text);
        self.close_suggestions();
    }

    pub fn clear(&mut self) {
        self.set(String::new());
    }

    pub fn paste(&mut self, text: &str) {
        self.editor.paste(text);
        self.close_suggestions();
    }

    /// The name being typed: what is right before the cursor.
    fn token(&self) -> &str {
        let before = &self.text()[..self.cursor()];
        &before[before.trim_end_matches(|c| is_word(c) || c == '.').len()..]
    }

    /// Chars of the last part of the name being typed, which is what the
    /// suggestions line up with.
    pub fn typed_len(&self) -> usize {
        let token = self.token();
        token.rsplit('.').next().unwrap_or(token).chars().count()
    }

    pub fn close_suggestions(&mut self) {
        self.suggestions.clear();
        self.selected = 0;
    }

    pub fn move_selection(&mut self, delta: isize) {
        let count = self.suggestions.len() as isize;
        if count > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(count) as usize;
        }
    }

    /// Recomputes the suggestions for the name at the cursor. Unless
    /// `forced`, an empty name suggests nothing.
    pub fn suggest(&mut self, engine: Engine, tables: &[SqlSchemaTable], forced: bool) {
        self.suggestions = self.find_suggestions(engine, tables, forced);
        self.selected = 0;
    }

    fn find_suggestions(
        &self,
        engine: Engine,
        tables: &[SqlSchemaTable],
        forced: bool,
    ) -> Vec<Suggestion> {
        let token = self.token();
        let before = &self.text()[..self.cursor() - token.len()];
        let line = before.rsplit('\n').next().unwrap_or(before);
        let in_literal = before.matches('\'').count() % 2 == 1 || line.contains("--");
        let mid_word = self.text()[self.cursor()..].starts_with(is_word);
        let is_number = token.starts_with(|c: char| c.is_ascii_digit());
        if in_literal || mid_word || is_number || (token.is_empty() && !forced) {
            return Vec::new();
        }

        let mut found = Vec::new();
        let typed;
        if let Some((owner, partial)) = token.rsplit_once('.') {
            typed = partial;
            for table in tables {
                if !owner.is_empty() && table.schema.eq_ignore_ascii_case(owner) {
                    found.push(table_suggestion(engine, table, false));
                }
            }
            for table in self.owned_by(owner, tables) {
                found.extend(column_suggestions(engine, table));
            }
        } else {
            typed = token;
            let mut names = Vec::new();
            for (index, table) in tables.iter().enumerate() {
                let new_schema = index == 0 || tables[index - 1].schema != table.schema;
                if new_schema && !table.schema.is_empty() {
                    names.push(Suggestion {
                        label: table.schema.clone(),
                        detail: String::from("schema"),
                        insert: format!("{}.", quoted(engine, &table.schema)),
                        keep_open: true,
                    });
                }
            }
            names.extend(tables.iter().map(|t| table_suggestion(engine, t, true)));
            let mut columns: Vec<Suggestion> = Vec::new();
            for (table, _) in self.mentioned(tables) {
                for column in column_suggestions(engine, table) {
                    if !columns.iter().any(|known| known.label == column.label) {
                        columns.push(column);
                    }
                }
            }
            if expects_table(before) {
                found = names;
            } else {
                found = columns;
                found.extend(names);
            }
        }

        let typed = typed.to_lowercase();
        let (mut matches, inner): (Vec<_>, Vec<_>) = found
            .into_iter()
            .filter(|s| s.label.to_lowercase().contains(&typed))
            .partition(|s| s.label.to_lowercase().starts_with(&typed));
        matches.extend(inner);
        // Nothing left to complete.
        if matches.len() == 1 && matches[0].insert == typed {
            matches.clear();
        }
        matches.truncate(MAX_SUGGESTIONS);
        matches
    }

    /// Tables that `owner` names in this query: by alias, by table name or
    /// by `schema.table`.
    fn owned_by<'a>(&self, owner: &str, tables: &'a [SqlSchemaTable]) -> Vec<&'a SqlSchemaTable> {
        let mut found: Vec<&SqlSchemaTable> = Vec::new();
        for (table, alias) in self.mentioned(tables) {
            let named = match &alias {
                Some(alias) => alias.eq_ignore_ascii_case(owner),
                None => is_named(table, owner),
            };
            if named && !found.iter().any(|known| std::ptr::eq(*known, table)) {
                found.push(table);
            }
        }
        found
    }

    /// The known tables written after FROM, JOIN, UPDATE or INTO anywhere in
    /// the query, each with its alias.
    fn mentioned<'a>(
        &self,
        tables: &'a [SqlSchemaTable],
    ) -> Vec<(&'a SqlSchemaTable, Option<String>)> {
        let words = words(self.text());
        let mut found = Vec::new();
        let mut in_tables = false;
        for (index, word) in words.iter().enumerate() {
            if let Some(takes_table) = keyword_takes_table(word) {
                in_tables = takes_table;
                continue;
            }
            let after_name = index > 0
                && words[index - 1] != ","
                && keyword_takes_table(&words[index - 1]).is_none();
            if !in_tables || after_name {
                continue;
            }
            let mut next = words.get(index + 1);
            if next.is_some_and(|word| word.eq_ignore_ascii_case("as")) {
                next = words.get(index + 2);
            }
            let alias = next
                .filter(|word| word.starts_with(is_word) && keyword_takes_table(word).is_none())
                .cloned();
            for table in tables.iter().filter(|table| is_named(table, word)) {
                found.push((table, alias.clone()));
            }
        }
        found
    }

    /// Writes the selected suggestion over the name being typed. Returns
    /// whether to keep suggesting.
    pub fn accept(&mut self) -> bool {
        let Some(suggestion) = self.suggestions.get(self.selected).cloned() else {
            return false;
        };
        let token = self.token();
        let typed = token.rsplit('.').next().unwrap_or(token).len();
        let cursor = self.cursor();
        self.editor
            .replace(cursor - typed..cursor, &suggestion.insert);
        self.close_suggestions();
        suggestion.keep_open
    }
}

/// The query split into names (dots and quotes included, quotes dropped)
/// and single punctuation chars.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        if is_word(c) || c == '.' {
            current.push(c);
        } else if c != '"' && c != '`' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            if !c.is_whitespace() {
                words.push(c.to_string());
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// `Some(true)` for the keywords a table name follows, `Some(false)` for
/// the ones that end a list of tables, `None` for anything else.
fn keyword_takes_table(word: &str) -> Option<bool> {
    match word.to_lowercase().as_str() {
        "from" | "join" | "into" | "update" | "table" => Some(true),
        "select" | "where" | "on" | "using" | "and" | "or" | "not" | "by" | "group" | "order"
        | "having" | "set" | "values" | "limit" | "offset" | "returning" | "union" | "inner"
        | "left" | "right" | "full" | "cross" | "natural" | "(" | ")" | ";" => Some(false),
        _ => None,
    }
}

fn expects_table(before: &str) -> bool {
    words(before)
        .iter()
        .rev()
        .find_map(|word| keyword_takes_table(word))
        .unwrap_or(true)
}

fn is_named(table: &SqlSchemaTable, name: &str) -> bool {
    match name.split_once('.') {
        Some((schema, name)) => {
            table.schema.eq_ignore_ascii_case(schema) && table.name.eq_ignore_ascii_case(name)
        }
        None => table.name.eq_ignore_ascii_case(name),
    }
}

/// `name` as it has to be written in a query: quoted only when the engine
/// would not read it back as is.
fn quoted(engine: Engine, name: &str) -> String {
    let plain = !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| {
            c == '_'
                || c.is_ascii_digit()
                || c.is_ascii_lowercase()
                || (c.is_ascii_uppercase() && engine != Engine::Postgres)
        });
    match engine {
        _ if plain => name.to_string(),
        Engine::Mysql => format!("`{}`", name.replace('`', "``")),
        Engine::Sqlite | Engine::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn table_suggestion(engine: Engine, table: &SqlSchemaTable, with_schema: bool) -> Suggestion {
    let name = quoted(engine, &table.name);
    let schema = with_schema && !table.schema.is_empty();
    Suggestion {
        label: table.name.clone(),
        detail: if schema {
            table.schema.clone()
        } else {
            String::from("tabla")
        },
        insert: if schema {
            format!("{}.{name}", quoted(engine, &table.schema))
        } else {
            name
        },
        keep_open: false,
    }
}

fn column_suggestions(
    engine: Engine,
    table: &SqlSchemaTable,
) -> impl Iterator<Item = Suggestion> + '_ {
    table.columns.iter().map(move |column| Suggestion {
        label: column.name.clone(),
        detail: column.data_type.clone(),
        insert: quoted(engine, &column.name),
        keep_open: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sql::ColumnInfo, text_editor};

    fn table(schema: &str, name: &str, columns: &[&str]) -> SqlSchemaTable {
        SqlSchemaTable {
            schema: schema.to_string(),
            name: name.to_string(),
            columns: columns
                .iter()
                .map(|name| ColumnInfo {
                    name: name.to_string(),
                    data_type: String::from("text"),
                    nullable: true,
                    primary_key: false,
                })
                .collect(),
            expanded: false,
        }
    }

    fn catalog() -> Vec<SqlSchemaTable> {
        vec![
            table("finanzas", "Pagos", &["id"]),
            table("monitoring", "crontab_jobs", &["job_name", "estado"]),
            table("monitoring", "monitores", &["id"]),
        ]
    }

    fn at(text: &str) -> QueryEditor {
        QueryEditor {
            editor: text_editor::tests::at(text),
            ..QueryEditor::default()
        }
    }

    fn labels(text: &str) -> Vec<String> {
        let mut editor = at(text);
        editor.suggest(Engine::Postgres, &catalog(), false);
        editor.suggestions.into_iter().map(|s| s.label).collect()
    }

    fn completed(text: &str) -> String {
        let mut editor = at(text);
        editor.suggest(Engine::Postgres, &catalog(), false);
        editor.accept();
        text_editor::tests::shown(&editor)
    }

    #[test]
    fn suggests_schemas_and_tables_by_prefix_first() {
        assert_eq!(labels("SELECT * FROM mon|"), ["monitoring", "monitores"]);
        assert_eq!(labels("SELECT * FROM jobs|"), ["crontab_jobs"]);
        assert_eq!(
            labels("SELECT * FROM monitoring.|"),
            ["crontab_jobs", "monitores"]
        );
        assert!(labels("SELECT * FROM |").is_empty());
        assert!(labels("SELECT 'mon|").is_empty());
        assert!(labels("SELECT 1 -- mon|").is_empty());
        assert!(labels("SELECT * FROM mo|n").is_empty());
    }

    #[test]
    fn suggests_columns_of_the_tables_in_the_query() {
        assert_eq!(
            labels("SELECT job| FROM monitoring.crontab_jobs"),
            ["job_name", "crontab_jobs"]
        );
        assert_eq!(
            labels("SELECT * FROM monitoring.crontab_jobs j WHERE j.|"),
            ["job_name", "estado"]
        );
        assert_eq!(
            labels("SELECT * FROM finanzas.\"Pagos\" p JOIN crontab_jobs AS c ON c.es|"),
            ["estado"]
        );
        assert!(labels("SELECT x.| FROM monitoring.crontab_jobs j").is_empty());
    }

    #[test]
    fn accepting_writes_a_name_the_engine_understands() {
        assert_eq!(
            completed("SELECT * FROM fin| LIMIT 1"),
            "SELECT * FROM finanzas.| LIMIT 1"
        );
        assert_eq!(
            completed("SELECT * FROM pag|"),
            "SELECT * FROM finanzas.\"Pagos\"|"
        );
        assert_eq!(
            completed("SELECT * FROM finanzas.p|"),
            "SELECT * FROM finanzas.\"Pagos\"|"
        );
        assert_eq!(
            completed("SELECT * FROM monitoring.cron|"),
            "SELECT * FROM monitoring.crontab_jobs|"
        );
        assert_eq!(quoted(Engine::Mysql, "a b"), "`a b`");
        assert_eq!(quoted(Engine::Sqlite, "Notas"), "Notas");
    }
}
