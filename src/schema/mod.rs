//! Schema cache: the in-memory mirror of the exposed Oracle schemas.
//!
//! PostgREST builds this from `pg_catalog`; here it is built from the Oracle
//! data dictionary (see `catalog.rs`).

pub mod catalog;
pub mod load;

use std::collections::HashMap;

use crate::config::IdentifierCase;

/// Oracle data type categories that need a distinct JSON representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnType {
    /// `NUMBER` with a non-zero scale.
    Number,
    /// `NUMBER` with scale 0, `INTEGER`, `BINARY_INTEGER`.
    Integer,
    /// `DATE` (includes a time part in Oracle).
    Date,
    Timestamp,
    TimestampTz,
    /// `VARCHAR2`, `CHAR`, `CLOB`, ...
    Text,
    /// `BOOLEAN` (23ai and later).
    Boolean,
    /// Native `JSON` (21c and later).
    Json,
    /// `BLOB`, `RAW`, `LONG RAW`.
    Binary,
    Other(String),
}

impl ColumnType {
    pub fn from_oracle_type(data_type: &str, data_scale: Option<i32>) -> Self {
        match data_type.to_ascii_uppercase().as_str() {
            "NUMBER" | "DECIMAL" | "NUMERIC" => match data_scale {
                Some(0) | None => Self::Integer,
                Some(_) => Self::Number,
            },
            "INTEGER" | "INT" | "BINARY_INTEGER" | "PLS_INTEGER" | "SMALLINT" => Self::Integer,
            "FLOAT" | "BINARY_FLOAT" | "BINARY_DOUBLE" => Self::Number,
            "DATE" => Self::Date,
            "TIMESTAMP" => Self::Timestamp,
            "TIMESTAMP WITH TIME ZONE" => Self::TimestampTz,
            "TIMESTAMP WITH LOCAL TIME ZONE" => Self::Timestamp,
            "CHAR" | "NCHAR" | "VARCHAR" | "VARCHAR2" | "NVARCHAR2" | "CLOB" | "NCLOB" | "LONG" => {
                Self::Text
            }
            "BOOLEAN" => Self::Boolean,
            "JSON" => Self::Json,
            "BLOB" | "RAW" | "LONG RAW" | "BFILE" => Self::Binary,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Self::Number | Self::Integer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// Name as stored in the data dictionary.
    pub name: String,
    pub data_type: ColumnType,
    /// Oracle's `DATA_TYPE` string, kept verbatim for OpenAPI output.
    pub type_name: String,
    pub nullable: bool,
    pub position: u32,
    /// `ALL_TAB_COLS.VIRTUAL_COLUMN = 'YES'`. Virtual columns are readable but
    /// cannot be written (Oracle raises ORA-54013), so `POST {}` must leave
    /// them out of its `DEFAULT` column list.
    pub virtual_column: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// Owner (Oracle schema).
    pub schema: String,
    /// Object name (table, view or resolved synonym target).
    pub name: String,
    pub kind: RelationKind,
    pub columns: Vec<Column>,
    pub primary_key: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationKind {
    Table,
    View,
    MaterializedView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cardinality {
    /// Many rows on the foreign side point to one row on the parent side.
    ManyToOne,
    OneToMany,
    OneToOne,
}

/// A foreign key edge usable for resource embedding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relationship {
    pub constraint_name: String,
    pub source_schema: String,
    pub source_table: String,
    pub source_columns: Vec<String>,
    pub target_schema: String,
    pub target_table: String,
    pub target_columns: Vec<String>,
    pub cardinality: Cardinality,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineParam {
    pub name: String,
    pub type_name: String,
    pub mode: ParamMode,
    pub position: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamMode {
    In,
    Out,
    InOut,
}

/// A callable exposed at `/rpc/<name>`: a standalone function/procedure or a
/// packaged one (`package.function`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routine {
    pub schema: String,
    pub package: Option<String>,
    pub name: String,
    pub params: Vec<RoutineParam>,
    /// Declared return type; `SYS_REFCURSOR` marks set-returning routines.
    pub return_type: Option<String>,
    pub is_procedure: bool,
}

impl Routine {
    pub fn url_name(&self) -> String {
        match &self.package {
            Some(package) => format!("{package}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SchemaCache {
    /// Keyed by `(owner, object name)` in data dictionary spelling.
    relations: HashMap<(String, String), Relation>,
    /// Case-insensitive lookup keys, to keep URLs lowercase-friendly.
    relations_ci: HashMap<(String, String), Vec<(String, String)>>,
    relationships: Vec<Relationship>,
    routines: HashMap<(String, String), Routine>,
    routines_ci: HashMap<(String, String), Vec<(String, String)>>,
    pub exposed_schemas: Vec<String>,
    pub identifier_case: IdentifierCase,
    /// Server version `(major, minor)` from the dictionary probe. `None` means
    /// it could not be determined, which is treated as a modern server.
    version: Option<(u32, u32)>,
}

impl SchemaCache {
    pub fn new(exposed_schemas: Vec<String>, identifier_case: IdentifierCase) -> Self {
        Self {
            exposed_schemas,
            identifier_case,
            ..Default::default()
        }
    }

    pub fn set_version(&mut self, version: Option<(u32, u32)>) {
        self.version = version;
    }

    pub fn version(&self) -> Option<(u32, u32)> {
        self.version
    }

    /// `JSON_OBJECT`/`JSON_ARRAYAGG`/`OFFSET`/`FETCH` need 12.1/12.2; anything
    /// older gets the hand-rolled SQL dialect. An unknown version is assumed
    /// modern, which is today's behaviour.
    pub fn legacy(&self) -> bool {
        self.version.is_some_and(|version| version < (12, 2))
    }

    pub fn insert_relation(&mut self, relation: Relation) {
        let key = (relation.schema.clone(), relation.name.clone());
        self.relations_ci
            .entry((key.0.to_ascii_lowercase(), key.1.to_ascii_lowercase()))
            .or_default()
            .push(key.clone());
        self.relations.insert(key, relation);
    }

    pub fn insert_relationship(&mut self, relationship: Relationship) {
        self.relationships.push(relationship);
    }

    pub fn insert_routine(&mut self, routine: Routine) {
        let key = (routine.schema.clone(), routine.url_name());
        self.routines_ci
            .entry((key.0.to_ascii_lowercase(), key.1.to_ascii_lowercase()))
            .or_default()
            .push(key.clone());
        self.routines.insert(key, routine);
    }

    pub fn relations(&self) -> impl Iterator<Item = &Relation> {
        self.relations.values()
    }

    pub fn relationships(&self) -> &[Relationship] {
        &self.relationships
    }

    pub fn routines(&self) -> impl Iterator<Item = &Routine> {
        self.routines.values()
    }

    /// Resolves a URL resource name to the data dictionary name. Exact matches
    /// win, otherwise a case-insensitive match is used so that lowercase URLs
    /// work against Oracle's uppercase identifiers.
    pub fn relation(&self, schema: &str, name: &str) -> Option<&Relation> {
        if let Some(found) = self.relations.get(&(schema.to_string(), name.to_string())) {
            return Some(found);
        }
        let candidates = self
            .relations_ci
            .get(&(schema.to_ascii_lowercase(), name.to_ascii_lowercase()))?;
        if candidates.len() == 1 {
            return self.relations.get(&candidates[0]);
        }
        candidates
            .iter()
            .filter_map(|key| self.relations.get(key))
            .find(|relation| relation.name.eq_ignore_ascii_case(name))
    }

    pub fn routine(&self, schema: &str, name: &str) -> Option<&Routine> {
        if let Some(found) = self.routines.get(&(schema.to_string(), name.to_string())) {
            return Some(found);
        }
        let candidates = self
            .routines_ci
            .get(&(schema.to_ascii_lowercase(), name.to_ascii_lowercase()))?;
        if candidates.len() == 1 {
            return self.routines.get(&candidates[0]);
        }
        candidates
            .iter()
            .filter_map(|key| self.routines.get(key))
            .find(|routine| routine.url_name().eq_ignore_ascii_case(name))
    }

    /// Looks up a relationship by `!hint`, which is either the constraint name
    /// or the target table name, like PostgREST does.
    pub fn relationship(
        &self,
        source_schema: &str,
        source_table: &str,
        target: &str,
        hint: Option<&str>,
    ) -> Result<&Relationship, crate::error::ApiError> {
        let candidates: Vec<&Relationship> = self
            .relationships
            .iter()
            .filter(|rel| {
                rel.source_schema.eq_ignore_ascii_case(source_schema)
                    && rel.source_table.eq_ignore_ascii_case(source_table)
                    && (rel.target_table.eq_ignore_ascii_case(target)
                        || rel.constraint_name.eq_ignore_ascii_case(target))
            })
            .collect();

        let filtered: Vec<&Relationship> = match hint {
            None => candidates,
            Some(hint) => candidates
                .into_iter()
                .filter(|rel| {
                    rel.constraint_name.eq_ignore_ascii_case(hint)
                        || rel.target_table.eq_ignore_ascii_case(hint)
                })
                .collect(),
        };

        match filtered.len() {
            0 => Err(crate::error::ApiError::no_relationship(
                source_table,
                target,
                hint,
                source_schema,
            )),
            1 => Ok(filtered[0]),
            _ => Err(crate::error::ApiError::ambiguous_relationship(
                source_table,
                target,
                serde_json::Value::Array(
                    filtered
                        .iter()
                        .map(|rel| {
                            serde_json::json!({
                                "constraint": rel.constraint_name,
                                "from": rel.source_table,
                                "to": rel.target_table,
                            })
                        })
                        .collect(),
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relation(schema: &str, name: &str) -> Relation {
        Relation {
            schema: schema.to_string(),
            name: name.to_string(),
            kind: RelationKind::Table,
            columns: vec![Column {
                name: "ID".to_string(),
                data_type: ColumnType::Integer,
                type_name: "NUMBER".to_string(),
                nullable: false,
                position: 1,
                virtual_column: false,
            }],
            primary_key: vec!["ID".to_string()],
        }
    }

    #[test]
    fn resolves_uppercase_names_from_lowercase_urls() {
        let mut cache = SchemaCache::new(vec!["API".into()], IdentifierCase::Lower);
        cache.insert_relation(relation("API", "TODOS"));
        assert_eq!(cache.relation("API", "todos").unwrap().name, "TODOS");
    }

    #[test]
    fn prefers_exact_match() {
        let mut cache = SchemaCache::new(vec!["API".into()], IdentifierCase::Preserve);
        cache.insert_relation(relation("API", "TODOS"));
        cache.insert_relation(relation("API", "todos"));
        assert_eq!(cache.relation("API", "todos").unwrap().name, "todos");
    }

    #[test]
    fn maps_oracle_types() {
        assert_eq!(
            ColumnType::from_oracle_type("NUMBER", Some(0)),
            ColumnType::Integer
        );
        assert_eq!(
            ColumnType::from_oracle_type("NUMBER", Some(2)),
            ColumnType::Number
        );
        assert_eq!(ColumnType::from_oracle_type("DATE", None), ColumnType::Date);
        assert_eq!(
            ColumnType::from_oracle_type("TIMESTAMP WITH TIME ZONE", None),
            ColumnType::TimestampTz
        );
        assert_eq!(ColumnType::from_oracle_type("CLOB", None), ColumnType::Text);
    }
}
