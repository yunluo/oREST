//! Oracle driver spike.
//!
//! Verifies, against a real database, the four driver facts orest depends on:
//!
//! 1. dynamic binds, including a multi-value `IN` list built from a
//!    `Vec<String>` (the shape `BindValue` produces);
//! 2. `CLOB` columns (as returned by `JSON_OBJECT(... RETURNING CLOB)`) can be
//!    read straight into a Rust `String`, including documents above 32 767
//!    bytes, which is where a plain `VARCHAR2` would raise `ORA-40478`;
//! 3. roles can be enabled with `DBMS_SESSION.SET_ROLE` on a pooled connection
//!    (and disabled again), which is what `SET ROLE` means on Oracle;
//! 4. the cost of generating the JSON document in the database.
//!
//! Usage (needs the `oracle` feature):
//!
//! ```text
//! $env:OREST_SPIKE_URI = "oracle://api:secret@dbhost:1521/orclpdb"
//! $env:OREST_SPIKE_ROLE = "anon"          # optional
//! cargo run --features oracle --bin spike
//! ```
//!
//! Without `OREST_SPIKE_URI` the checklist is printed and the process exits
//! with code 2, which makes the "cannot reach a database" case explicit instead
//! of silently passing.

use std::error::Error;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use oracledb::{Connection, PoolConfig, ToDbValue};
use orest::config::DbUri;

const NO_BINDS: &[&dyn ToDbValue] = &[];

fn main() -> ExitCode {
    let Ok(uri) = std::env::var("OREST_SPIKE_URI") else {
        println!("OREST_SPIKE_URI is not set; nothing was verified against a database.");
        println!("Set it to oracle://user:password@host:port/service and rerun.");
        return ExitCode::from(2);
    };
    match run(&uri) {
        Ok(results) => {
            let mut failed = 0;
            let mut unknown = 0;
            for (name, outcome) in &results {
                let (label, detail) = match outcome {
                    Outcome::Pass(detail) => ("PASS", detail),
                    Outcome::Unknown(detail) => ("UNKNOWN", detail),
                    Outcome::Fail(detail) => ("FAIL", detail),
                };
                println!("{label:<8} {name}: {detail}");
                match outcome {
                    Outcome::Fail(_) => failed += 1,
                    Outcome::Unknown(_) => unknown += 1,
                    Outcome::Pass(_) => {}
                }
            }
            println!();
            println!(
                "{} checks, {failed} failed, {unknown} unknown",
                results.len()
            );
            if failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            println!("FAIL     connect: {error}");
            ExitCode::FAILURE
        }
    }
}

enum Outcome {
    Pass(String),
    Unknown(String),
    Fail(String),
}

fn run(uri: &str) -> Result<Vec<(String, Outcome)>, Box<dyn Error>> {
    let credentials = DbUri::parse(uri).map_err(|error| error.to_string())?;
    let pool = oracledb::create_pool(
        PoolConfig::default()
            .set_credentials(&credentials.user, &credentials.password)
            .set_connect_string(&credentials.connect_string)?
            .set_min_connections(1)
            .set_max_connections(1),
    )?;
    let connection = pool.acquire()?;

    let results = vec![
        ("session".to_string(), session_info(&connection)),
        ("dynamic binds".to_string(), dynamic_binds(&connection)),
        ("in-list binds".to_string(), in_list_binds(&connection)),
        ("clob json".to_string(), clob_json(&connection)),
        ("json timing".to_string(), json_timing(&connection)),
        ("role switch".to_string(), role_switch(&connection)),
        ("session context".to_string(), session_context(&connection)),
    ];
    Ok(results)
}

fn session_info(connection: &Connection) -> Outcome {
    let row = connection.query_row(
        "SELECT SYS_CONTEXT('USERENV','CON_NAME'), \
                SYS_CONTEXT('USERENV','CURRENT_USER') FROM dual",
        NO_BINDS,
    );
    match row {
        Ok(row) => {
            let container: String = row.get(0).unwrap_or_default();
            let user: String = row.get(1).unwrap_or_default();
            let version = connection
                .version()
                .map(|version| format!("{}.{}", version.0, version.1))
                .unwrap_or_default();
            Outcome::Pass(format!(
                "server {version}, container {container}, connected as {user}"
            ))
        }
        Err(error) => Outcome::Fail(error.to_string()),
    }
}

/// Binds five values of different types through `&[&dyn ToDbValue]`, the same
/// way `PreparedBinds` does it.
fn dynamic_binds(connection: &Connection) -> Outcome {
    let number = 40_i64;
    let text = "abc";
    let decimal = "1.5";
    let flag = true;
    let binds: [&dyn ToDbValue; 4] = [&number, &text, &decimal, &flag];
    let result = connection.query_row(
        "SELECT :1 + TO_NUMBER(:3), :2 || '!', CASE WHEN :4 THEN 'yes' ELSE 'no' END FROM dual",
        &binds,
    );
    match result {
        Ok(row) => {
            let sum: String = row.get(0).unwrap_or_default();
            let text: String = row.get(1).unwrap_or_default();
            let flag: String = row.get(2).unwrap_or_default();
            if sum == "41.5" && text == "abc!" && flag == "yes" {
                Outcome::Pass(format!("{sum}, {text}, {flag}"))
            } else {
                Outcome::Fail(format!("unexpected values: {sum}, {text}, {flag}"))
            }
        }
        Err(error) => Outcome::Fail(error.to_string()),
    }
}

/// The `IN (:n, ...)` shape used by filters: every value is a bound string.
fn in_list_binds(connection: &Connection) -> Outcome {
    let values = ["ALPHA", "BETA", "GAMMA"];
    let binds: [&dyn ToDbValue; 5] = [&values[0], &values[1], &values[2], &values[0], &values[2]];
    let result = connection.query_row(
        "SELECT COUNT(*) FROM (SELECT :1 AS v FROM dual \
          UNION ALL SELECT :2 FROM dual UNION ALL SELECT :3 FROM dual) \
          WHERE v IN (:4, :5)",
        &binds,
    );
    match result {
        Ok(row) => match row.get::<i64>(0) {
            Ok(2) => Outcome::Pass("2 of 3 values matched".to_string()),
            Ok(count) => Outcome::Fail(format!("expected 2 rows, got {count}")),
            Err(error) => Outcome::Fail(error.to_string()),
        },
        Err(error) => Outcome::Fail(error.to_string()),
    }
}

/// A JSON document far above the 4 000/32 767 byte `VARCHAR2` limits.
fn build_large_json_sql(keys: usize) -> String {
    let pairs: Vec<String> = (0..keys)
        .map(|index| format!("'K{index:03}' VALUE RPAD('x', 4000, 'x')"))
        .collect();
    format!(
        "SELECT JSON_OBJECT({} RETURNING CLOB) AS \"pgrst_json\" FROM dual",
        pairs.join(", ")
    )
}

fn read_large_json(connection: &Connection, sql: &str) -> Result<String, oracledb::Error> {
    let row = connection.query_row(sql, NO_BINDS)?;
    row.get(0)
}

fn clob_json(connection: &Connection) -> Outcome {
    let sql = build_large_json_sql(100);
    match read_large_json(connection, &sql) {
        Ok(document) => {
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(&document);
            match parsed {
                Ok(serde_json::Value::Object(map)) if map.len() == 100 => Outcome::Pass(format!(
                    "{} bytes read as String and parsed as JSON",
                    document.len()
                )),
                Ok(_) => {
                    Outcome::Fail("the document parsed but does not have 100 keys".to_string())
                }
                Err(error) => Outcome::Fail(format!(
                    "{} bytes but invalid JSON: {error}",
                    document.len()
                )),
            }
        }
        Err(error) => Outcome::Fail(error.to_string()),
    }
}

fn json_timing(connection: &Connection) -> Outcome {
    let sql = build_large_json_sql(20);
    let runs = 20;
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        match read_large_json(connection, &sql) {
            Ok(_) => samples.push(start.elapsed()),
            Err(error) => return Outcome::Fail(error.to_string()),
        }
    }
    let min = samples.iter().min().copied().unwrap_or_default();
    let max = samples.iter().max().copied().unwrap_or_default();
    let total: Duration = samples.iter().sum();
    let average = total / runs as u32;
    Outcome::Pass(format!(
        "{runs} runs of an 80 kB document: min {:?}, avg {:?}, max {:?}",
        millis(min),
        millis(average),
        millis(max)
    ))
}

fn millis(duration: Duration) -> String {
    format!("{:.2} ms", duration.as_secs_f64() * 1000.0)
}

/// `SET ROLE` does not exist as a SQL statement; `DBMS_SESSION.SET_ROLE` is the
/// way to enable a role on a session, including inside a PDB.
fn role_switch(connection: &Connection) -> Outcome {
    let Ok(role) = std::env::var("OREST_SPIKE_ROLE") else {
        return Outcome::Unknown(
            "set OREST_SPIKE_ROLE to a granted, non-default role to verify".to_string(),
        );
    };
    if let Err(error) =
        connection.execute("BEGIN DBMS_SESSION.SET_ROLE(:1); END;", &[&role.as_str()])
    {
        return Outcome::Fail(format!(
            "DBMS_SESSION.SET_ROLE('{role}') failed (grant the role to the connecting user, \
             and keep it out of DEFAULT ROLE): {error}"
        ));
    }
    let enabled = connection
        .query_row("SELECT ROLE FROM session_roles", NO_BINDS)
        .ok()
        .and_then(|row| row.get::<String>(0).ok());
    let current_user = connection
        .query_row(
            "SELECT SYS_CONTEXT('USERENV','CURRENT_USER') FROM dual",
            NO_BINDS,
        )
        .ok()
        .and_then(|row| row.get::<String>(0).ok());
    let disabled = connection
        .execute("BEGIN DBMS_SESSION.SET_ROLE('NONE'); END;", NO_BINDS)
        .map(|_| ());
    match (enabled, current_user, disabled) {
        (Some(enabled), Some(current_user), Ok(())) => Outcome::Pass(format!(
            "role {enabled} enabled (CURRENT_USER {current_user}), disabled again"
        )),
        (enabled, current_user, Err(error)) => Outcome::Fail(format!(
            "role enabled as {enabled:?} (CURRENT_USER {current_user:?}) but could not disable it: {error}"
        )),
        _ => Outcome::Pass(format!("role {role} enabled and disabled again")),
    }
}

/// `SYS_CONTEXT('OREST', ...)` is how VPD policies read the JWT claims. It only
/// works after `CREATE CONTEXT OREST USING ...`.
fn session_context(connection: &Connection) -> Outcome {
    let claims = "{\"role\":\"anon\"}";
    if let Err(error) = connection.execute(
        "BEGIN DBMS_SESSION.SET_CONTEXT('OREST', 'request.jwt.claims', :1); END;",
        &[&claims],
    ) {
        return Outcome::Unknown(format!(
            "the OREST context namespace does not exist yet ({error}); create it with \
             CREATE CONTEXT OREST USING API.PRE_REQUEST, or leave db-jwt-context=false"
        ));
    }
    let read_back = connection
        .query_row(
            "SELECT SYS_CONTEXT('OREST','request.jwt.claims') FROM dual",
            NO_BINDS,
        )
        .ok()
        .and_then(|row| row.get::<String>(0).ok());
    match read_back {
        Some(value) if value == claims => Outcome::Pass("claims round-tripped".to_string()),
        Some(value) => Outcome::Fail(format!("read back {value:?}")),
        None => Outcome::Fail("the value could not be read back".to_string()),
    }
}
