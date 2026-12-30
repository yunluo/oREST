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

use std::fmt::Write as _;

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

/// Whether a configured procedure name is a plain dotted Oracle identifier:
/// `PRE_REQUEST` or `API.PRE_REQUEST` (up to three segments: schema, package,
/// procedure). The configuration loader uses it so a typo fails at startup.
pub fn is_valid_procedure_name(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').map(str::trim).collect();
    !parts.is_empty()
        && parts.len() <= 3
        && parts.iter().all(|part| {
            let mut chars = part.chars();
            let valid = !part.is_empty() && part.len() <= 128;
            valid
                && chars
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | '#'))
        })
}

/// `db-pre-request`: one PL/SQL procedure called once per request, after the
/// session setup and inside the request transaction. PostgREST calls a
/// PostgreSQL function with the configured name; on Oracle the equivalent is
/// an anonymous block (`BEGIN ...; END;`), which also accepts functions.
pub fn pre_request(procedure: &str) -> Result<SqlQuery, ApiError> {
    if !is_valid_procedure_name(procedure) {
        return Err(ApiError::from_db(
            None,
            format!("invalid pre-request procedure name: {procedure}"),
            None,
        ));
    }
    let parts: Vec<String> = procedure
        .split('.')
        .map(|part| quote(part.trim()))
        .collect();
    Ok(SqlQuery::plain(
        format!("BEGIN {}; END;", parts.join(".")),
        Vec::new(),
    ))
}

pub fn set_role(role: Option<&str>) -> Result<SqlQuery, ApiError> {
    let command = match role {
        Some(role) => {
            validate_identifier("role", role)?;
            role.to_string()
        }
        None => "NONE".to_string(),
    };
    Ok(SqlQuery::plain(
        "BEGIN DBMS_SESSION.SET_ROLE(:1); END;",
        vec![BindValue::Text(command)],
    ))
}

pub fn set_current_schema(schema: &str) -> Result<SqlQuery, ApiError> {
    validate_identifier("schema", schema)?;
    Ok(SqlQuery::plain(
        format!("ALTER SESSION SET CURRENT_SCHEMA = {}", quote(schema)),
        Vec::new(),
    ))
}

pub fn set_context(key: &str, value: &str) -> SqlQuery {
    SqlQuery::plain(
        "BEGIN DBMS_SESSION.SET_CONTEXT('OREST', :1, :2); END;",
        vec![
            BindValue::Text(key.to_string()),
            BindValue::Text(value.to_string()),
        ],
    )
}

/// One anonymous block pinning the ISO-8601 `NLS` formats and the decimal
/// separator, applied once per request on the session.
///
/// Every value travels as text (`BindValue::Text`), so Oracle converts it with
/// the session's `NLS_DATE_FORMAT`/`NLS_TIMESTAMP_FORMAT` settings when it
/// compares it against a `DATE`/`TIMESTAMP` column. Those settings default to
/// the server locale (`DD-MON-RR`), which makes an ISO-8601 filter value fail
/// with `ORA-01861`, so they are pinned to ISO-8601 here. `NLS_NUMERIC_CHARACTERS`
/// is pinned to `.,` for the same reason: JSON numbers and filter values are
/// bound as text, and a locale that uses `,` as the decimal separator would
/// reject `1.5` with `ORA-01722`.
///
/// Four settings in one block cost one round trip instead of four
/// `ALTER SESSION` statements. The block runs before the request's first
/// statement, so a possible implicit commit of `ALTER SESSION` cannot affect
/// the request transaction.
pub fn nls_block() -> SqlQuery {
    // `SET_NLS` takes the format as a quoted string literal, so the value is
    // wrapped in tripled quotes (`'''…'''`) on the SQL side.
    SqlQuery::plain(
        "BEGIN \
         DBMS_SESSION.SET_NLS('NLS_DATE_FORMAT', '''YYYY-MM-DD\"T\"HH24:MI:SS'''); \
         DBMS_SESSION.SET_NLS('NLS_TIMESTAMP_FORMAT', '''YYYY-MM-DD\"T\"HH24:MI:SSXFF'''); \
         DBMS_SESSION.SET_NLS('NLS_TIMESTAMP_TZ_FORMAT', '''YYYY-MM-DD\"T\"HH24:MI:SSXFFTZH:TZM'''); \
         DBMS_SESSION.SET_NLS('NLS_NUMERIC_CHARACTERS', '''.,'''); \
         END;",
        Vec::new(),
    )
}

/// One anonymous block that puts the session back into a neutral state before
/// the connection is returned to the pool — role, optional context and the
/// default schema in a single round trip. The context namespace only exists
/// when `db-jwt-context` is enabled, so clearing it is optional. Any failure
/// inside the block fails the whole reset, which discards the connection —
/// the same outcome a partially failed statement sequence had.
pub fn reset(default_schema: &str, clear_jwt_context: bool) -> Result<SqlQuery, ApiError> {
    validate_identifier("schema", default_schema)?;
    let mut block = String::from("BEGIN\n  DBMS_SESSION.SET_ROLE('NONE');\n");
    if clear_jwt_context {
        // All three arguments are passed explicitly: the Oracle documentation
        // does not show DEFAULT NULL on `client_identifier` in every release,
        // and a one-argument call would raise PLS-00306, which would make the
        // reset fail and discard every pooled connection.
        block.push_str("  DBMS_SESSION.CLEAR_CONTEXT('OREST', NULL, NULL);\n");
    }
    let _ = write!(
        block,
        "  EXECUTE IMMEDIATE 'ALTER SESSION SET CURRENT_SCHEMA = {}';\nEND;",
        quote(default_schema)
    );
    Ok(SqlQuery::plain(block, Vec::new()))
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
    fn resets_the_session_in_one_block() {
        let statement = reset("API", true).unwrap();
        assert!(statement.sql.starts_with("BEGIN"), "{}", statement.sql);
        assert!(
            statement.sql.contains("SET_ROLE('NONE')"),
            "{}",
            statement.sql
        );
        assert!(
            statement.sql.contains("CLEAR_CONTEXT('OREST', NULL, NULL)"),
            "{}",
            statement.sql
        );
        assert!(
            statement
                .sql
                .contains("ALTER SESSION SET CURRENT_SCHEMA = \"API\""),
            "{}",
            statement.sql
        );
        assert_eq!(statement.binds, Vec::<BindValue>::new());
        // Without the OREST context namespace, clearing it would fail.
        let statement = reset("API", false).unwrap();
        assert!(
            !statement.sql.contains("CLEAR_CONTEXT"),
            "{}",
            statement.sql
        );
        // The schema is validated before it is embedded.
        assert!(reset("API; --", false).is_err());
    }

    #[test]
    fn nls_formats_are_iso_8601_in_one_block() {
        let statement = nls_block();
        assert!(statement.sql.starts_with("BEGIN"), "{}", statement.sql);
        assert!(
            statement.sql.contains("NLS_DATE_FORMAT"),
            "{}",
            statement.sql
        );
        assert!(
            statement.sql.contains("'''YYYY-MM-DD\"T\"HH24:MI:SS'''"),
            "{}",
            statement.sql
        );
        assert!(statement.sql.contains("NLS_TIMESTAMP_FORMAT"));
        assert!(statement.sql.contains("NLS_TIMESTAMP_TZ_FORMAT"));
        assert!(statement.sql.contains("TZH:TZM"));
        assert!(
            statement.sql.contains("NLS_NUMERIC_CHARACTERS', '''.,'''"),
            "{}",
            statement.sql
        );
        assert_eq!(statement.binds, Vec::<BindValue>::new());
    }

    #[test]
    fn pre_request_is_a_quoted_anonymous_block() {
        let statement = pre_request("api.pre_request").unwrap();
        assert_eq!(statement.sql, "BEGIN \"api\".\"pre_request\"; END;");
        assert_eq!(statement.binds, Vec::<BindValue>::new());

        let statement = pre_request("PRE_REQUEST").unwrap();
        assert_eq!(statement.sql, "BEGIN \"PRE_REQUEST\"; END;");

        // Injection attempts and malformed names are rejected.
        for bad in [
            "api.pre_request; DROP TABLE x",
            "api.pre request",
            "",
            "a.b.c.d",
        ] {
            assert!(pre_request(bad).is_err(), "{bad} must be rejected");
        }
    }
}
