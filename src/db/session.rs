//! Session statements needed to reproduce PostgREST's per-request session
//! setup on Oracle.
//!
//! | PostgREST (PostgreSQL)                | orest (Oracle)                                      |
//! | ------------------------------------- | --------------------------------------------------- |
//! | `SET LOCAL ROLE <role>`               | `DBMS_SESSION.SET_ROLE(<role>)` / `...SET_ROLE('NONE')` |
//! | `search_path = <schema>`              | `ALTER SESSION SET CURRENT_SCHEMA = <schema>`       |
//! | `set_config('request.jwt.claims', ..)`| `DBMS_SESSION.SET_CONTEXT('OREST', key, value)`     |
//! | `statement_timeout`                   | driver call timeout (`set_call_timeout`)            |
//!
//! `SET ROLE` is a SQL\*Plus command, not a SQL statement, so the roles are
//! enabled through `DBMS_SESSION.SET_ROLE`, which takes its argument as a
//! string and therefore can (and does) use a bind variable.

use crate::error::ApiError;
use crate::sql::ident::quote;
use crate::sql::{BindValue, SqlQuery};

/// Oracle roles cannot be bound as identifiers, so only plain identifiers are
/// accepted (the value itself is bound to `DBMS_SESSION.SET_ROLE`).
fn validate_identifier(kind: &str, value: &str) -> Result<(), ApiError> {
    let valid = !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '#'));
    if valid {
        Ok(())
    } else {
        Err(ApiError::new(
            axum::http::StatusCode::UNAUTHORIZED,
            "PGRST301",
            format!("Invalid {kind}: {value}"),
        ))
    }
}

pub fn set_role(role: Option<&str>) -> Result<SqlQuery, ApiError> {
    let command = match role {
        Some(role) => {
            validate_identifier("role", role)?;
            role.to_string()
        }
        None => "NONE".to_string(),
    };
    Ok(SqlQuery {
        sql: "BEGIN DBMS_SESSION.SET_ROLE(:1); END;".to_string(),
        binds: vec![BindValue::Text(command)],
    })
}

pub fn set_current_schema(schema: &str) -> Result<SqlQuery, ApiError> {
    validate_identifier("schema", schema)?;
    Ok(SqlQuery {
        sql: format!("ALTER SESSION SET CURRENT_SCHEMA = {}", quote(schema)),
        binds: Vec::new(),
    })
}

pub fn set_context(key: &str, value: &str) -> SqlQuery {
    SqlQuery {
        sql: "BEGIN DBMS_SESSION.SET_CONTEXT('OREST', :1, :2); END;".to_string(),
        binds: vec![
            BindValue::Text(key.to_string()),
            BindValue::Text(value.to_string()),
        ],
    }
}

pub fn clear_context() -> SqlQuery {
    SqlQuery {
        sql: "BEGIN DBMS_SESSION.CLEAR_CONTEXT('OREST'); END;".to_string(),
        binds: Vec::new(),
    }
}

/// ISO-8601 `NLS` settings, applied once per request on the session.
///
/// Every value travels as text (`BindValue::Text`), so Oracle converts it with
/// the session's `NLS_DATE_FORMAT`/`NLS_TIMESTAMP_FORMAT` settings when it
/// compares it against a `DATE`/`TIMESTAMP` column. Those settings default to
/// the server locale (`DD-MON-RR`), which makes an ISO-8601 filter value fail
/// with `ORA-01861`, so they are pinned to ISO-8601 here.
///
/// The statements run before the request's first statement, so a possible
/// implicit commit of `ALTER SESSION` cannot affect the request transaction.
pub fn nls_formats() -> Vec<SqlQuery> {
    vec![
        alter_session("NLS_DATE_FORMAT", "YYYY-MM-DD\"T\"HH24:MI:SS"),
        alter_session("NLS_TIMESTAMP_FORMAT", "YYYY-MM-DD\"T\"HH24:MI:SSXFF"),
        alter_session(
            "NLS_TIMESTAMP_TZ_FORMAT",
            "YYYY-MM-DD\"T\"HH24:MI:SSXFFTZH:TZM",
        ),
    ]
}

fn alter_session(parameter: &str, value: &str) -> SqlQuery {
    SqlQuery {
        sql: format!("ALTER SESSION SET {parameter} = '{value}'"),
        binds: Vec::new(),
    }
}

/// Statements that put the session back into a neutral state before the
/// connection is returned to the pool. The context namespace only exists when
/// `db-jwt-context` is enabled, so clearing it is optional.
pub fn reset(default_schema: &str, clear_jwt_context: bool) -> Result<Vec<SqlQuery>, ApiError> {
    let mut statements = vec![set_role(None)?];
    if clear_jwt_context {
        statements.push(clear_context());
    }
    statements.push(set_current_schema(default_schema)?);
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enables_roles_through_dbms_session() {
        let query = set_role(Some("ADMIN")).unwrap();
        assert!(query.sql.contains("DBMS_SESSION.SET_ROLE"));
        assert_eq!(query.binds, vec![BindValue::Text("ADMIN".to_string())]);
        let disable = set_role(None).unwrap();
        assert_eq!(disable.binds, vec![BindValue::Text("NONE".to_string())]);
    }

    #[test]
    fn rejects_injection_in_identifiers() {
        assert!(set_role(Some("ADMIN; DROP USER X")).is_err());
        assert!(set_current_schema("API; --").is_err());
    }

    #[test]
    fn context_values_are_bound() {
        let query = set_context("request.jwt.claims", "{\"role\":\"admin\"}");
        assert!(query.sql.contains(":1"));
        assert_eq!(query.binds.len(), 2);
    }

    #[test]
    fn resets_the_session() {
        let statements = reset("API", true).unwrap();
        assert_eq!(statements.len(), 3);
        assert!(statements[0].sql.contains("SET_ROLE"));
        assert!(statements[1].sql.contains("CLEAR_CONTEXT"));
        assert!(statements[2].sql.contains("CURRENT_SCHEMA"));
        // Without the OREST context namespace, clearing it would fail.
        assert_eq!(reset("API", false).unwrap().len(), 2);
    }

    #[test]
    fn nls_formats_are_iso_8601() {
        let statements = nls_formats();
        assert_eq!(statements.len(), 3);
        assert!(statements[0].sql.contains("NLS_DATE_FORMAT"));
        assert!(
            statements[0].sql.contains("YYYY-MM-DD\"T\"HH24:MI:SS"),
            "{}",
            statements[0].sql
        );
        assert!(statements[1].sql.contains("NLS_TIMESTAMP_FORMAT"));
        assert!(statements[2].sql.contains("NLS_TIMESTAMP_TZ_FORMAT"));
        assert!(statements[2].sql.contains("TZH:TZM"));
        assert!(statements.iter().all(|query| query.binds.is_empty()));
    }
}
