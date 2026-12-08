use std::collections::BTreeMap;

use sqlx::{AssertSqlSafe, SqliteConnection};

use crate::{
    convert::ConversionError,
    syntax::{grouped, ident, keyword, name, predicate, tokens, validate_identifier},
    values::Kind,
};

pub(crate) struct Column {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) not_null: bool,
    pub(crate) default: Option<String>,
}

impl Column {
    pub(crate) fn error(&self, table: &str, reason: impl Into<String>) -> ConversionError {
        column_error(table, &self.name, reason)
    }
}

pub(crate) struct Table {
    pub(crate) name: String,
    pub(crate) columns: Vec<Column>,
    pub(crate) primary: Vec<String>,
    pub(crate) identity: Option<Identity>,
    pub(crate) checks: Vec<String>,
    pub(crate) indexes: Vec<Index>,
    pub(crate) foreign_keys: Vec<ForeignKey>,
}

pub(crate) struct Identity {
    pub(crate) column: String,
    pub(crate) high_water: i64,
}

pub(crate) struct Index {
    pub(crate) name: Option<String>,
    pub(crate) unique: bool,
    pub(crate) columns: Vec<(String, bool)>,
    pub(crate) predicate: Option<String>,
}

pub(crate) struct ForeignKey {
    pub(crate) columns: Vec<String>,
    pub(crate) target: String,
    pub(crate) references: Vec<Option<String>>,
    pub(crate) update: &'static str,
    pub(crate) delete: &'static str,
}

pub(crate) async fn read(db: &mut SqliteConnection) -> Result<Vec<Table>, ConversionError> {
    let encoding: String = sqlx::query_scalar("PRAGMA main.encoding")
        .fetch_one(&mut *db)
        .await?;
    if encoding != "UTF-8" {
        return Err(ConversionError::unsupported(
            "database",
            "expected UTF-8 SQLite encoding",
        ));
    }
    let shadow: Option<String> = sqlx::query_scalar(
        "SELECT name FROM main.sqlite_schema WHERE lower(name) IN (
            'pragma_table_list', 'pragma_table_xinfo', 'pragma_index_list',
            'pragma_index_xinfo', 'pragma_foreign_key_list', 'pragma_foreign_key_check'
         ) AND type IN ('table', 'view') LIMIT 1",
    )
    .fetch_optional(&mut *db)
    .await?;
    if let Some(name) = shadow {
        return Err(ConversionError::unsupported(
            name,
            "name shadows a SQLite schema reader",
        ));
    }
    let objects = sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT s.name, coalesce(t.type, s.type), s.sql, coalesce(t.strict, 0)
         FROM main.sqlite_schema s LEFT JOIN pragma_table_list t
           ON t.schema = 'main' AND t.name = s.name AND s.type = 'table'
         WHERE s.type != 'index' AND s.name NOT GLOB 'sqlite_*' ORDER BY s.name",
    )
    .fetch_all(&mut *db)
    .await?;
    if objects.is_empty() {
        return Err(ConversionError::unsupported(
            "database",
            "no tables to migrate",
        ));
    }
    for (name, kind, _, _) in &objects {
        validate_identifier(name, name)?;
        if kind != "table" {
            return Err(ConversionError::unsupported(
                name,
                format!("unsupported SQLite object ({kind})"),
            ));
        }
    }
    let mut tables = Vec::with_capacity(objects.len());
    for (name, _, sql, strict) in objects {
        tables.push(read_table(db, name, &sql, strict).await?);
    }
    resolve_foreign_keys(&mut tables)?;
    for table in tables.iter().filter(|t| !t.foreign_keys.is_empty()) {
        let is_broken = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check(?1, 'main'))",
        )
        .bind(&table.name)
        .fetch_one(&mut *db)
        .await
        .map_err(|_| {
            ConversionError::unsupported(&table.name, "SQLite could not verify the foreign keys")
        })?;
        if is_broken {
            return Err(ConversionError::unsupported(
                &table.name,
                "existing rows violate a foreign key",
            ));
        }
    }
    Ok(tables)
}

async fn read_table(
    db: &mut SqliteConnection,
    table: String,
    ddl: &str,
    strict: i64,
) -> Result<Table, ConversionError> {
    let tokens = tokens(ddl);
    validate_ddl(&table, &tokens)?;
    let fields = sqlx::query_as::<_, (String, String, i64, Option<String>, i64, i64)>(
        "SELECT name, type, \"notnull\", dflt_value, pk, hidden
         FROM pragma_table_xinfo(?1, 'main') ORDER BY cid",
    )
    .bind(&table)
    .fetch_all(&mut *db)
    .await?;
    if fields.len() > 1600 {
        return Err(ConversionError::unsupported(
            &table,
            "PostgreSQL allows at most 1600 table columns",
        ));
    }
    let mut columns = Vec::with_capacity(fields.len());
    let mut primary = BTreeMap::new();
    let mut integer_pk = None;
    for (name, declared, not_null, default, pk, hidden) in fields {
        validate_identifier(&format!("{table}.{name}"), &name)?;
        if ["tableoid", "xmin", "cmin", "xmax", "cmax", "ctid"].contains(&name.as_str()) {
            return Err(column_error(
                &table,
                &name,
                "name is a PostgreSQL system column",
            ));
        }
        if hidden != 0 {
            return Err(column_error(&table, &name, "generated or hidden column"));
        }
        let inferred = if strict != 0 && declared.eq_ignore_ascii_case("ANY") {
            None
        } else {
            Kind::declared(&declared)
        };
        let kind = match inferred {
            Some(kind) => kind,
            None => infer(db, &table, &name).await?,
        };
        if pk != 0 {
            if kind == Kind::Json {
                return Err(column_error(&table, &name, "JSON cannot be a primary key"));
            }
            if declared.trim().eq_ignore_ascii_case("INTEGER") {
                integer_pk = Some(name.clone());
            }
            primary.insert(pk, name.clone());
        }
        let default = default
            .map(|default| {
                kind.default_sql(&crate::syntax::tokens(&default))
                    .map_err(|reason| column_error(&table, &name, reason))
            })
            .transpose()?;
        columns.push(Column {
            name,
            kind,
            not_null: not_null != 0 || pk != 0,
            default,
        });
    }
    let (indexes, has_primary_index) = indexes(db, &table, &columns).await?;
    let identity = match integer_pk {
        Some(column) if primary.len() == 1 && !has_primary_index => {
            if columns
                .iter()
                .any(|c| c.name == column && c.default.is_some())
            {
                return Err(column_error(
                    &table,
                    &column,
                    "SQLite rowid aliases with an explicit default are unsupported",
                ));
            }
            let high_water = if tokens.iter().any(|token| keyword(token, "AUTOINCREMENT")) {
                sqlx::query_scalar("SELECT seq FROM main.sqlite_sequence WHERE name = ?1")
                    .bind(&table)
                    .fetch_optional(&mut *db)
                    .await?
                    .unwrap_or(0)
            } else {
                0
            };
            Some(Identity { column, high_water })
        }
        _ => None,
    };
    let checks = checks(&table, &columns, &tokens)?;
    let foreign_keys = foreign_keys(db, &table).await?;
    Ok(Table {
        name: table,
        columns,
        primary: primary.into_values().collect(),
        identity,
        checks,
        indexes,
        foreign_keys,
    })
}

fn validate_ddl(table: &str, tokens: &[&str]) -> Result<(), ConversionError> {
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).copied().unwrap_or_default();
        let reason = match token.to_ascii_uppercase().as_str() {
            "COLLATE" if !name(next).is_some_and(|n| keyword(&n, "BINARY")) => {
                "only SQLite BINARY collation is supported"
            }
            "CONFLICT" if i > 0 && keyword(tokens[i - 1], "ON") => {
                "explicit SQLite ON CONFLICT policies are unsupported"
            }
            "DEFERRABLE" if i == 0 || !keyword(tokens[i - 1], "NOT") => {
                "deferrable foreign keys are unsupported"
            }
            "INITIALLY" | "MATCH" => "explicit foreign-key timing or MATCH clauses are unsupported",
            _ => continue,
        };
        return Err(ConversionError::unsupported(table, reason));
    }
    Ok(())
}

fn checks(table: &str, columns: &[Column], ddl: &[&str]) -> Result<Vec<String>, ConversionError> {
    ddl.iter()
        .enumerate()
        .filter(|(_, token)| keyword(token, "CHECK"))
        .map(|(i, _)| {
            let expr = grouped(&mut &ddl[i + 1..])
                .ok_or_else(|| ConversionError::unsupported(table, "unsupported CHECK clause"))?;
            predicate(table, columns, expr)
        })
        .collect()
}

async fn infer(
    db: &mut SqliteConnection,
    table: &str,
    column: &str,
) -> Result<Kind, ConversionError> {
    let col = ident(column);
    let query = format!(
        "SELECT DISTINCT typeof({col}) FROM main.{} WHERE {col} IS NOT NULL LIMIT 2",
        ident(table)
    );
    let types: Vec<String> = sqlx::query_scalar(AssertSqlSafe(query))
        .fetch_all(db)
        .await?;
    let types: Vec<_> = types.iter().map(String::as_str).collect();
    match types.as_slice() {
        [] => Err(column_error(
            table,
            column,
            "untyped column has no non-NULL values to infer a type",
        )),
        ["integer"] => Ok(Kind::Integer),
        ["real"] => Ok(Kind::Real),
        ["text"] => Ok(Kind::Text),
        ["blob"] => Ok(Kind::Blob),
        _ => Err(column_error(
            table,
            column,
            "untyped column has mixed SQLite storage classes",
        )),
    }
}

async fn indexes(
    db: &mut SqliteConnection,
    table: &str,
    columns: &[Column],
) -> Result<(Vec<Index>, bool), ConversionError> {
    let entries = sqlx::query_as::<_, (String, i64, String, i64)>(
        "SELECT name, \"unique\", origin, partial FROM pragma_index_list(?1, 'main') ORDER BY name",
    )
    .bind(table)
    .fetch_all(&mut *db)
    .await?;
    let mut indexes = Vec::new();
    let mut has_primary_index = false;
    for (index, unique, origin, partial) in entries {
        let cols = sqlx::query_as::<_, (Option<String>, i64, String)>(
            "SELECT name, \"desc\", coll FROM pragma_index_xinfo(?1, 'main') WHERE \"key\" = 1 ORDER BY seqno",
        )
        .bind(&index)
        .fetch_all(&mut *db)
        .await?;
        let object = format!("{table}.{index}");
        if cols.len() > 32 {
            return Err(ConversionError::unsupported(
                &object,
                "PostgreSQL allows at most 32 index keys",
            ));
        }
        let mut keys = Vec::with_capacity(cols.len());
        for (name, desc, coll) in cols {
            let name =
                name.ok_or_else(|| ConversionError::unsupported(&object, "expression index"))?;
            if !keyword(&coll, "BINARY") {
                return Err(column_error(
                    table,
                    &name,
                    "index uses a non-BINARY collation",
                ));
            }
            if columns
                .iter()
                .any(|c| c.name == name && c.kind == Kind::Json)
            {
                return Err(column_error(
                    table,
                    &name,
                    "PostgreSQL JSON has no B-tree index",
                ));
            }
            keys.push((name, desc != 0));
        }
        if origin == "pk" {
            has_primary_index = true;
            continue;
        }
        let condition = if partial != 0 {
            let sql: String = sqlx::query_scalar(
                "SELECT sql FROM main.sqlite_schema WHERE type = 'index' AND name = ?1",
            )
            .bind(&index)
            .fetch_one(&mut *db)
            .await?;
            let tokens = tokens(&sql);
            // The final index key parenthesis precedes WHERE. Skip quoted identifiers and
            // literals while tracking nesting inside the CREATE INDEX column list.
            let mut rest = tokens.as_slice();
            let start = rest
                .iter()
                .position(|&token| token == "(")
                .ok_or_else(|| ConversionError::unsupported(&object, "missing index keys"))?;
            rest = &rest[start..];
            grouped(&mut rest)
                .ok_or_else(|| ConversionError::unsupported(&object, "invalid index keys"))?;
            let [where_word, clause @ ..] = rest else {
                return Err(ConversionError::unsupported(
                    &object,
                    "missing partial index predicate",
                ));
            };
            if !keyword(where_word, "WHERE") {
                return Err(ConversionError::unsupported(
                    &object,
                    "invalid partial index predicate",
                ));
            }
            Some(predicate(table, columns, clause)?)
        } else {
            None
        };
        let name = if origin == "u" {
            None
        } else {
            validate_identifier(&object, &index)?;
            Some(index)
        };
        indexes.push(Index {
            name,
            unique: unique != 0,
            columns: keys,
            predicate: condition,
        });
    }
    Ok((indexes, has_primary_index))
}

async fn foreign_keys(
    db: &mut SqliteConnection,
    table: &str,
) -> Result<Vec<ForeignKey>, ConversionError> {
    let entries = sqlx::query_as::<_, (i64, String, String, Option<String>, String, String)>(
        "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete
         FROM pragma_foreign_key_list(?1, 'main') ORDER BY id, seq",
    )
    .bind(table)
    .fetch_all(db)
    .await?;
    let mut keys = BTreeMap::new();
    for (id, target, column, reference, update, delete) in entries {
        let key = keys.entry(id).or_insert(ForeignKey {
            columns: Vec::new(),
            target,
            references: Vec::new(),
            update: action(table, &update)?,
            delete: action(table, &delete)?,
        });
        key.columns.push(column);
        key.references.push(reference);
    }
    Ok(keys.into_values().collect())
}

fn action(table: &str, action: &str) -> Result<&'static str, ConversionError> {
    match action {
        "NO ACTION" => Ok("NO ACTION"),
        "RESTRICT" => Ok("RESTRICT"),
        "CASCADE" => Ok("CASCADE"),
        "SET NULL" => Ok("SET NULL"),
        "SET DEFAULT" => Ok("SET DEFAULT"),
        _ => Err(ConversionError::unsupported(
            table,
            "unknown foreign-key action",
        )),
    }
}

fn resolve_foreign_keys(tables: &mut [Table]) -> Result<(), ConversionError> {
    let targets: BTreeMap<_, _> = tables
        .iter()
        .map(|t| {
            let columns = t
                .columns
                .iter()
                .map(|c| (c.name.to_ascii_lowercase(), (c.name.clone(), c.kind)))
                .collect::<BTreeMap<_, _>>();
            (
                t.name.to_ascii_lowercase(),
                (t.name.clone(), columns, t.primary.clone()),
            )
        })
        .collect();
    for table in tables {
        for key in &mut table.foreign_keys {
            let (target, columns, primary) = targets
                .get(&key.target.to_ascii_lowercase())
                .ok_or_else(|| {
                    ConversionError::unsupported(
                        &table.name,
                        format!("missing referenced table {}", key.target),
                    )
                })?;
            key.target.clone_from(target);
            for (position, (local, remote)) in
                key.columns.iter_mut().zip(&mut key.references).enumerate()
            {
                let col = table
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(local))
                    .ok_or_else(|| {
                        column_error(&table.name, local, "missing foreign-key column")
                    })?;
                local.clone_from(&col.name);
                let reference = remote
                    .as_ref()
                    .or_else(|| primary.get(position))
                    .ok_or_else(|| {
                        col.error(&table.name, "missing referenced primary-key column")
                    })?;
                let (name, kind) =
                    columns
                        .get(&reference.to_ascii_lowercase())
                        .ok_or_else(|| {
                            col.error(&table.name, "missing referenced foreign-key column")
                        })?;
                if col.kind != *kind || *kind == Kind::Json {
                    return Err(col.error(
                        &table.name,
                        format!("foreign-key type differs or is unsupported at {target}.{name}"),
                    ));
                }
                *remote = Some(name.clone());
            }
        }
    }
    Ok(())
}

fn column_error(table: &str, column: &str, reason: impl Into<String>) -> ConversionError {
    ConversionError::unsupported(format!("{table}.{column}"), reason)
}
