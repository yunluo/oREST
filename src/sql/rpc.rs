//! SQL for `/rpc/{name}`.
//!
//! Oracle has no `SELECT * FROM function()` for arbitrary PL/SQL functions, so:
//!
//! * a scalar/JSON returning function is called from a `SELECT ... FROM DUAL`,
//!   wrapped in a one-key `JSON_OBJECT` so the response layer can unwrap it;
//! * a procedure is called from an anonymous `BEGIN ...; END;` block.
//!
//! `SYS_REFCURSOR` results and `OUT`/`IN OUT` parameters are not supported:
//! the driver we use has no portable way to fetch a ref cursor or read an OUT
//! bind, so they are reported as PGRST127 instead of silently misbehaving.

use crate::error::ApiError;
use crate::schema::{ParamMode, Routine};
use crate::sql::ident::quote;
use crate::sql::{BindValue, JsonKind, RowAssembly, SqlQuery};

/// Key of the wrapper document used to read a function result as JSON.
pub const RESULT_KEY: &str = "v";

#[derive(Debug)]
pub enum RpcCall {
    /// A `SELECT` returning one `pgrst_json` document. `wrapped` is set when
    /// the function result still sits in a one-key `JSON_OBJECT` and has to be
    /// unwrapped by the response layer.
    Query { query: SqlQuery, wrapped: bool },
    /// An anonymous PL/SQL block.
    Call(SqlQuery),
}

pub fn build(
    routine: &Routine,
    args: &[(String, BindValue)],
    legacy: bool,
) -> Result<RpcCall, ApiError> {
    check_supported(routine)?;

    let name = qualified_name(routine);
    let positional = positional_arguments(routine, args)?;
    let placeholders: Vec<String> = positional
        .iter()
        .enumerate()
        .map(|(index, _)| format!(":{}", index + 1))
        .collect();
    let binds: Vec<BindValue> = positional.into_iter().map(|(_, value)| value).collect();
    let call = format!("{name}({})", placeholders.join(", "));

    if routine.is_procedure {
        return Ok(RpcCall::Call(SqlQuery::plain(
            format!("BEGIN {call}; END;"),
            binds,
        )));
    }

    let return_type = routine.return_type.as_deref().unwrap_or_default();
    if return_type.to_ascii_uppercase().contains("JSON") {
        // The function already produces JSON text; it is the response body.
        return Ok(RpcCall::Query {
            query: SqlQuery::plain(format!("SELECT {call} AS \"pgrst_json\" FROM DUAL"), binds),
            wrapped: false,
        });
    }
    if legacy {
        // No `JSON_OBJECT`: the scalar result is selected plainly and the
        // fetch layer wraps it into the same one-key document.
        let kind = if return_type_is_numeric(return_type) {
            JsonKind::Number
        } else {
            JsonKind::Text
        };
        return Ok(RpcCall::Query {
            query: SqlQuery {
                sql: format!("SELECT {call} AS \"V\" FROM DUAL"),
                binds,
                assembly: Some(RowAssembly {
                    keys: vec![(RESULT_KEY.to_string(), kind)],
                    total: false,
                    nulls_stripped: false,
                }),
            },
            wrapped: true,
        });
    }
    Ok(RpcCall::Query {
        query: SqlQuery::plain(
            format!(
                "SELECT JSON_OBJECT('{RESULT_KEY}' VALUE {call} RETURNING CLOB) AS \"pgrst_json\" FROM DUAL"
            ),
            binds,
        ),
        wrapped: true,
    })
}

/// Whether a declared return type reaches the response as a JSON number.
fn return_type_is_numeric(return_type: &str) -> bool {
    matches!(
        return_type.trim().to_ascii_uppercase().as_str(),
        "NUMBER"
            | "INTEGER"
            | "INT"
            | "SMALLINT"
            | "FLOAT"
            | "REAL"
            | "DOUBLE PRECISION"
            | "BINARY_INTEGER"
            | "BINARY_FLOAT"
            | "BINARY_DOUBLE"
            | "DECIMAL"
            | "NUMERIC"
            | "PLS_INTEGER"
    )
}

/// Rejects routines the driver cannot read back: `OUT` binds and ref cursors.
fn check_supported(routine: &Routine) -> Result<(), ApiError> {
    if routine
        .params
        .iter()
        .any(|param| param.mode != ParamMode::In)
    {
        return Err(ApiError::not_implemented(
            "routines with OUT or IN OUT parameters are not supported yet",
        ));
    }
    let return_type = routine.return_type.as_deref().unwrap_or_default();
    let upper = return_type.to_ascii_uppercase();
    // Oracle's data dictionary spells the type `REF CURSOR` (with a space),
    // while PL/SQL code writes `SYS_REFCURSOR`.
    if upper.contains("REFCURSOR") || upper.contains("REF CURSOR") {
        return Err(ApiError::not_implemented(
            "routines returning SYS_REFCURSOR are not supported yet",
        ));
    }
    Ok(())
}

fn qualified_name(routine: &Routine) -> String {
    let mut parts = vec![quote(&routine.schema)];
    if let Some(package) = &routine.package {
        parts.push(quote(package));
    }
    parts.push(quote(&routine.name));
    parts.join(".")
}

/// Turns named arguments into the positional list Oracle expects. Parameters
/// without a value are only allowed at the end, which matches how the
/// functions are declared with defaults.
///
/// An empty argument name marks the request body of a non-JSON (or scalar
/// JSON) call; it binds to the routine's single input parameter, which is how
/// `text/plain` / `application/octet-stream` calls work.
fn positional_arguments(
    routine: &Routine,
    args: &[(String, BindValue)],
) -> Result<Vec<(String, BindValue)>, ApiError> {
    let mut resolved: Vec<Option<BindValue>> = vec![None; routine.params.len()];
    for (name, value) in args {
        if name.is_empty() {
            if routine.params.len() != 1 {
                return Err(ApiError::no_rpc(
                    &routine.schema,
                    &format!("{} with an unnamed body parameter", routine.url_name()),
                ));
            }
            resolved[0] = Some(value.clone());
            continue;
        }
        let index = routine
            .params
            .iter()
            .position(|param| param.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                ApiError::no_rpc(
                    &routine.schema,
                    &format!("{} with parameter {}", routine.url_name(), name),
                )
            })?;
        resolved[index] = Some(value.clone());
    }

    let last = resolved.iter().rposition(Option::is_some);
    let Some(last) = last else {
        if routine.params.is_empty() {
            return Ok(Vec::new());
        }
        return Err(ApiError::no_rpc(&routine.schema, &routine.url_name()));
    };
    let mut positional = Vec::with_capacity(last + 1);
    for (index, value) in resolved.into_iter().take(last + 1).enumerate() {
        let param = &routine.params[index];
        match value {
            Some(value) => positional.push((param.name.clone(), value)),
            None => {
                return Err(ApiError::no_rpc(
                    &routine.schema,
                    &format!("{} without parameter {}", routine.url_name(), param.name),
                ));
            }
        }
    }
    Ok(positional)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::RoutineParam;

    fn routine(return_type: Option<&str>, is_procedure: bool) -> Routine {
        Routine {
            schema: "API".to_string(),
            package: None,
            name: "ADD_ONE".to_string(),
            params: vec![RoutineParam {
                name: "P_VALUE".to_string(),
                type_name: "NUMBER".to_string(),
                mode: ParamMode::In,
                position: 1,
            }],
            return_type: return_type.map(str::to_string),
            is_procedure,
        }
    }

    fn args(value: &str) -> Vec<(String, BindValue)> {
        vec![("p_value".to_string(), BindValue::Number(value.to_string()))]
    }

    #[test]
    fn scalar_functions_are_wrapped_for_json_unwrapping() {
        let call = build(&routine(Some("NUMBER"), false), &args("2"), false).unwrap();
        match call {
            RpcCall::Query { query, wrapped } => {
                assert!(wrapped);
                assert_eq!(
                    query.sql,
                    "SELECT JSON_OBJECT('v' VALUE \"API\".\"ADD_ONE\"(:1) RETURNING CLOB) AS \"pgrst_json\" FROM DUAL"
                );
                assert_eq!(query.binds, vec![BindValue::Number("2".to_string())]);
            }
            RpcCall::Call(_) => panic!("expected a query"),
        }
    }

    #[test]
    fn legacy_servers_select_the_scalar_with_an_assembly() {
        let call = build(&routine(Some("NUMBER"), false), &args("2"), true).unwrap();
        match call {
            RpcCall::Query { query, wrapped } => {
                assert!(wrapped);
                assert!(!query.sql.contains("JSON_OBJECT"), "{}", query.sql);
                assert_eq!(
                    query.sql,
                    "SELECT \"API\".\"ADD_ONE\"(:1) AS \"V\" FROM DUAL"
                );
                let assembly = query.assembly.expect("an assembly");
                assert_eq!(assembly.keys, vec![("v".to_string(), JsonKind::Number)]);
            }
            RpcCall::Call(_) => panic!("expected a query"),
        }
    }

    #[test]
    fn json_functions_are_returned_verbatim() {
        let call = build(&routine(Some("JSON"), false), &args("2"), false).unwrap();
        match call {
            RpcCall::Query { query, wrapped } => {
                assert!(!wrapped);
                assert_eq!(
                    query.sql,
                    "SELECT \"API\".\"ADD_ONE\"(:1) AS \"pgrst_json\" FROM DUAL"
                );
            }
            RpcCall::Call(_) => panic!("expected a query"),
        }
    }

    #[test]
    fn packaged_routines_use_package_qualified_names() {
        let mut routine = routine(Some("NUMBER"), false);
        routine.package = Some("MATH".to_string());
        let call = build(&routine, &args("1"), false).unwrap();
        match call {
            RpcCall::Query { query, .. } => {
                assert!(query.sql.contains("\"API\".\"MATH\".\"ADD_ONE\"(:1)"));
            }
            RpcCall::Call(_) => panic!("expected a query"),
        }
    }

    #[test]
    fn procedures_become_anonymous_blocks() {
        let call = build(&routine(None, true), &args("1"), false).unwrap();
        match call {
            RpcCall::Call(query) => {
                assert_eq!(query.sql, "BEGIN \"API\".\"ADD_ONE\"(:1); END;");
            }
            RpcCall::Query { .. } => panic!("expected a block"),
        }
    }

    #[test]
    fn refcursors_and_out_parameters_are_reported() {
        let mut cursor = routine(Some("SYS_REFCURSOR"), false);
        cursor.name = "LIST".to_string();
        assert_eq!(build(&cursor, &[], false).unwrap_err().code, "PGRST127");

        let mut with_out = routine(Some("NUMBER"), true);
        with_out.params[0].mode = ParamMode::Out;
        assert_eq!(
            build(&with_out, &args("1"), false).unwrap_err().code,
            "PGRST127"
        );
    }

    #[test]
    fn unknown_parameters_are_rejected() {
        let err = build(
            &routine(Some("NUMBER"), false),
            &[("nope".to_string(), BindValue::Number("1".to_string()))],
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "PGRST202");
    }

    #[test]
    fn an_unnamed_body_binds_to_the_single_parameter() {
        let call = build(
            &routine(Some("VARCHAR2"), false),
            &[(String::new(), BindValue::Text("hello".to_string()))],
            false,
        )
        .unwrap();
        match call {
            RpcCall::Query { query, .. } => {
                assert_eq!(query.binds, vec![BindValue::Text("hello".to_string())]);
            }
            RpcCall::Call(_) => panic!("expected a query"),
        }

        // A routine with more than one parameter cannot take an unnamed body.
        let mut two_params = routine(Some("NUMBER"), false);
        two_params.params.push(RoutineParam {
            name: "P_OTHER".to_string(),
            type_name: "NUMBER".to_string(),
            mode: ParamMode::In,
            position: 2,
        });
        let err = build(
            &two_params,
            &[(String::new(), BindValue::Number("1".to_string()))],
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "PGRST202");
    }

    #[test]
    fn ref_cursor_spelling_with_a_space_is_also_recognised() {
        let mut cursor = routine(Some("REF CURSOR"), false);
        cursor.name = "LIST".to_string();
        assert_eq!(build(&cursor, &[], false).unwrap_err().code, "PGRST127");
    }

    #[test]
    fn missing_arguments_before_a_provided_one_are_rejected() {
        let mut routine = routine(Some("NUMBER"), false);
        routine.params.push(RoutineParam {
            name: "P_OTHER".to_string(),
            type_name: "NUMBER".to_string(),
            mode: ParamMode::In,
            position: 2,
        });
        let err = build(
            &routine,
            &[("p_other".to_string(), BindValue::Number("1".to_string()))],
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "PGRST202");
    }
}
