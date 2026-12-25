use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use diesel::{
    connection::SimpleConnection,
    prelude::*,
    result::Error as DieselError,
    sql_types::{Bool, Jsonb, Nullable, Oid, Text},
};
use serde::Deserialize;
use serde_json::Value;
use sql_traits::parity::{Caller, Case, Table, identifier, text_of};
use sqlparser::{ast::Statement, dialect::PostgreSqlDialect, parser::Parser};

use crate::Outcome;

diesel::table! {
    pg_catalog.pg_class (oid) {
        oid -> Oid,
        relname -> Text,
        relnamespace -> Oid,
        relkind -> CChar,
    }
}

diesel::table! {
    pg_catalog.pg_namespace (oid) {
        oid -> Oid,
        nspname -> Text,
    }
}

diesel::table! {
    pg_catalog.pg_rewrite (oid) {
        oid -> Oid,
        ev_class -> Oid,
    }
}

diesel::table! {
    pg_catalog.pg_depend (classid, objid, refclassid, refobjid) {
        classid -> Oid,
        objid -> Oid,
        refclassid -> Oid,
        refobjid -> Oid,
    }
}

diesel::table! {
    pg_catalog.pg_roles (rolname) {
        rolname -> Text,
    }
}

diesel::allow_tables_to_appear_in_same_query!(pg_class, pg_namespace, pg_rewrite, pg_depend);

/// One row as `to_jsonb` prints it.
#[derive(QueryableByName)]
struct JsonbRow {
    #[diesel(sql_type = Jsonb)]
    row: Value,
}

/// A PostgreSQL 18 database of one case, dropped with the roles the case's schema creates on
/// [`Database::cleanup`] or on drop.
pub(crate) struct Database {
    connection: PgConnection,
    cleanup: Cleanup,
}

/// The statements dropping a case's database and roles, run on the admin connection by
/// [`Cleanup::run`] or on drop.
struct Cleanup {
    admin: PgConnection,
    statements: Vec<String>,
}

impl Cleanup {
    /// Run the remaining drops in order.
    ///
    /// # Errors
    /// Returns the database's error when a drop fails, leaving the rest to the next call.
    fn run(&mut self) -> Result<()> {
        while let Some(statement) = self.statements.first() {
            self.admin.batch_execute(statement)?;
            self.statements.remove(0);
        }
        Ok(())
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Err(error) = self.run() {
            let _ = writeln!(std::io::stderr(), "Database cleanup failed {error:#}");
        }
    }
}

impl Database {
    /// Create a database holding the case's roles, schema and seed, applied as the table
    /// owner.
    ///
    /// # Errors
    /// Returns the cause when [`Database::empty`] fails or PostgreSQL refuses the schema or
    /// the seed.
    pub(crate) fn seeded(url: &str, case: &Case) -> Result<Self> {
        let mut database = Self::empty(url, case)?;
        database
            .connection
            .batch_execute(&case.schema)
            .with_context(|| format!("Applying the schema of {}", case.name))?;
        database
            .connection
            .batch_execute(&case.seed)
            .with_context(|| format!("Applying the seed of {}", case.name))?;
        Ok(database)
    }

    /// Create an empty database on the cluster `url` names, for the case's schema to run on.
    ///
    /// # Errors
    /// Returns the cause when the cluster is not PostgreSQL 18 or already holds one of the
    /// case's roles.
    pub(crate) fn empty(url: &str, case: &Case) -> Result<Self> {
        let mut database_url = url::Url::parse(url).context("Parsing the cluster URL")?;
        database_url
            .query_pairs_mut()
            .append_pair("connect_timeout", "10");
        let mut admin = PgConnection::establish(database_url.as_str())?;
        admin.batch_execute("SET statement_timeout = '30s'; SET lock_timeout = '5s'")?;
        let version = diesel::select(current_setting("server_version_num"))
            .get_result::<String>(&mut admin)?;
        postgres_18(&version)?;
        let mut roles = Vec::new();
        for statement in Parser::parse_sql(&PostgreSqlDialect {}, &case.schema)
            .with_context(|| format!("Parsing the roles {} creates", case.name))?
        {
            if let Statement::CreateRole(role) = statement {
                roles.extend(
                    role.names
                        .into_iter()
                        .map(|name| name.to_string().trim_matches('"').to_owned()),
                );
            }
        }
        let occupied = pg_roles::table
            .filter(pg_roles::rolname.eq_any(&roles))
            .count()
            .get_result::<i64>(&mut admin)?;
        ensure!(
            occupied == 0,
            "The cluster already holds a role {} creates",
            case.name
        );
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let name = format!("rlspar_{}_{nonce}", std::process::id());
        admin.batch_execute(&format!("CREATE DATABASE {}", identifier(&name)))?;
        let mut statements = vec![format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            identifier(&name)
        )];
        statements.extend(
            roles
                .iter()
                .map(|role| format!("DROP ROLE IF EXISTS {}", identifier(role))),
        );
        let cleanup = Cleanup { admin, statements };
        database_url.set_path(&format!("/{name}"));
        let connection = PgConnection::establish(database_url.as_str())?;
        let mut database = Self {
            connection,
            cleanup,
        };
        database.connection.batch_execute(
            "SET statement_timeout = '30s'; SET lock_timeout = '5s'; SET TIME ZONE 'UTC'; \
             SET DateStyle = 'ISO, MDY'; SET bytea_output = 'hex'",
        )?;
        Ok(database)
    }

    /// The connection to the case's database, logged in as the table owner.
    pub(crate) fn connection(&mut self) -> &mut PgConnection {
        &mut self.connection
    }

    /// Read every row of `table`, spelled as SQL, as the owner without policy filtering.
    ///
    /// # Errors
    /// Returns the database's error when the read fails.
    pub(crate) fn rows(&mut self, table: &str) -> Result<Vec<Value>> {
        // The case names the table at run time and the row is read whole as `to_jsonb`, which
        // no typed schema expresses.
        Ok(
            diesel::sql_query(format!("SELECT to_jsonb(t) AS row FROM {table} t"))
                .load::<JsonbRow>(&mut self.connection)?
                .into_iter()
                .map(|row| row.row)
                .collect(),
        )
    }

    /// Drop the database and the roles this case created.
    ///
    /// # Errors
    /// Returns the database's error when a drop fails, leaving the rest to the next call.
    pub(crate) fn cleanup(&mut self) -> Result<()> {
        self.cleanup.run()
    }
}

/// Refuse a cluster whose `server_version_num` is not of the PostgreSQL 18 series.
fn postgres_18(version: &str) -> Result<()> {
    ensure!(
        version.parse::<u32>().ok().map(|number| number / 10_000) == Some(18),
        "The cluster's server_version_num {version} is not PostgreSQL 18"
    );
    Ok(())
}

#[derive(QueryableByName)]
pub(crate) struct KeyRow {
    #[diesel(sql_type = Text)]
    pub key: String,
}

/// One stored row as its key and the version the transaction that last wrote it gave it.
#[derive(QueryableByName)]
struct StoredRow {
    #[diesel(sql_type = Text)]
    key: String,
    #[diesel(sql_type = Text)]
    version: String,
}

/// The keys whose row version differs between two snapshots, rows added or removed included.
fn changed(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .cloned()
        .collect()
}

#[diesel::declare_sql_function]
extern "SQL" {
    fn current_setting(name: Text) -> Text;
    fn set_config(name: Text, value: Text, local: Bool) -> Text;
    fn to_regclass(name: Text) -> Nullable<Oid>;
}

/// `EXPLAIN (FORMAT JSON)` of an `UPDATE`, holding its one plan.
#[derive(Deserialize)]
struct ExplainedUpdate {
    #[serde(rename = "Plan")]
    plan: ModifyTable,
}

/// The plan node writing the relation an `UPDATE` lands on.
#[derive(Deserialize)]
struct ModifyTable {
    #[serde(rename = "Schema")]
    schema: String,
    #[serde(rename = "Relation Name")]
    relation: String,
    #[serde(rename = "Alias")]
    alias: String,
    /// The plan producing each updated row, its new values first.
    #[serde(rename = "Plans")]
    plans: [Subplan; 1],
}

/// A plan node with the expressions it outputs, deparsed.
#[derive(Deserialize)]
struct Subplan {
    #[serde(rename = "Output")]
    output: Vec<String>,
}

/// One row of `EXPLAIN` output.
#[derive(QueryableByName)]
struct Explained {
    #[diesel(sql_type = Text, column_name = "QUERY PLAN")]
    plan: String,
}

/// Run a caller's read and collect the returned row keys.
pub(crate) fn visible(
    connection: &mut PgConnection,
    table: &Table,
    caller: &Caller,
    statement: &str,
) -> Result<BTreeSet<String>> {
    connection.batch_execute("BEGIN")?;
    let result = (|| {
        act_as(connection, caller)?;
        // The case supplies its statement and row key at runtime.
        let rows = diesel::sql_query(format!(
            "SELECT {} AS key FROM ({statement}) q",
            table.key_sql(|key| text_of("q", key)),
        ))
        .load::<KeyRow>(connection)?;
        Ok(rows.into_iter().map(|row| row.key).collect())
    })();
    connection.batch_execute("ROLLBACK")?;
    result
}

/// Run a caller's write and measure changed row versions before rolling it back.
pub(crate) fn write(
    connection: &mut PgConnection,
    table: &Table,
    caller: &Caller,
    statement: &str,
) -> Result<Outcome> {
    connection.batch_execute("BEGIN")?;
    let result = (|| {
        let versions = versions_query(connection, table)?;
        let before = stored(connection, &versions)?;
        act_as(connection, caller)?;
        // The case supplies its write statement at runtime.
        if let Err(error) = diesel::sql_query(statement).execute(connection) {
            if let DieselError::DatabaseError(_, information) = &error
                && let Some(sqlstate) = information.sqlstate()
            {
                return Ok(Outcome::Rejected(sqlstate.to_string()));
            }
            return Err(error.into());
        }
        connection.batch_execute("RESET ROLE")?;
        Ok(Outcome::Applied(changed(
            &before,
            &stored(connection, &versions)?,
        )))
    })();
    connection.batch_execute("ROLLBACK")?;
    result
}

/// The query reading each row version of the relation a write on `table` lands on, named under
/// `table`'s key.
///
/// A view has no row versions, so the rows read are those of the table PostgreSQL rewrites a
/// write through it onto, rows the write moves out of the view included. PostgreSQL's own plan
/// of `UPDATE view SET column = column` names that table and the expression over it each key
/// column writes. PostgreSQL checks that plan against each view owner's privileges, and an owner
/// may not update the key, so the plan runs under the connection's privileges, every view the
/// write expands through made `security_invoker` inside a savepoint it then rolls back. Runs
/// inside a transaction the caller rolls back, which undoes that change when planning fails.
fn versions_query(connection: &mut PgConnection, table: &Table) -> Result<String> {
    let name = identifier(&table.name);
    let Some(view) = pg_class::table
        .filter(pg_class::oid.nullable().eq(to_regclass(&name)))
        .filter(pg_class::relkind.eq(b'v'))
        .select(pg_class::oid)
        .first::<u32>(connection)
        .optional()?
    else {
        return Ok(format!(
            "SELECT {} AS key, CAST(t.xmin AS TEXT) AS version FROM {name} t",
            table.key_sql(|key| text_of("t", key)),
        ));
    };
    connection.batch_execute("SAVEPOINT plan")?;
    for (schema, relation) in expanded_views(connection, view)? {
        connection.batch_execute(&format!(
            "ALTER VIEW {}.{} SET (security_invoker = true)",
            identifier(&schema),
            identifier(&relation),
        ))?;
    }
    let mut written = None;
    let mut expressions = BTreeMap::new();
    for key in &table.key {
        let column = identifier(key);
        // The typed DSL cannot spell `EXPLAIN`, and the case supplies the view and key at runtime.
        let explained = diesel::sql_query(format!(
            "EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) UPDATE {name} SET {column} = {column}"
        ))
        .get_result::<Explained>(connection)
        .with_context(|| format!("Resolving what key column {key} of view {name} writes"))?;
        let [ExplainedUpdate { plan }] =
            serde_json::from_str::<[ExplainedUpdate; 1]>(&explained.plan)?;
        let [Subplan { output }] = plan.plans;
        let expression = output
            .into_iter()
            .next()
            .context("The plan of a write through a view outputs no value")?;
        expressions.insert(key.as_str(), expression);
        written = Some((plan.schema, plan.relation, plan.alias));
    }
    connection.batch_execute("ROLLBACK TO SAVEPOINT plan")?;
    let (schema, relation, alias) = written.context("A measured view declares no key")?;
    let alias = identifier(&alias);
    Ok(format!(
        "SELECT {} AS key, CAST({alias}.xmin AS TEXT) AS version FROM {}.{} {alias}",
        table.key_sql(|key| format!("CAST(({}) AS TEXT)", expressions[key])),
        identifier(&schema),
        identifier(&relation),
    ))
}

/// The schema and name of `view` and of every view its rewrite rules reach, transitively.
fn expanded_views(connection: &mut PgConnection, view: u32) -> Result<Vec<(String, String)>> {
    let mut expanded = BTreeSet::from([view]);
    let mut frontier = vec![view];
    while let Some(relation) = frontier.pop() {
        let referenced = pg_rewrite::table
            .inner_join(pg_depend::table.on(pg_depend::objid.eq(pg_rewrite::oid)))
            .inner_join(pg_class::table.on(pg_class::oid.eq(pg_depend::refobjid)))
            .filter(pg_rewrite::ev_class.eq(relation))
            .filter(
                pg_depend::classid
                    .nullable()
                    .eq(to_regclass("pg_catalog.pg_rewrite")),
            )
            .filter(
                pg_depend::refclassid
                    .nullable()
                    .eq(to_regclass("pg_catalog.pg_class")),
            )
            .filter(pg_class::relkind.eq(b'v'))
            .select(pg_class::oid)
            .load::<u32>(connection)?;
        frontier.extend(
            referenced
                .into_iter()
                .filter(|referenced| expanded.insert(*referenced)),
        );
    }
    Ok(pg_class::table
        .inner_join(pg_namespace::table.on(pg_namespace::oid.eq(pg_class::relnamespace)))
        .filter(pg_class::oid.eq_any(expanded))
        .select((pg_namespace::nspname, pg_class::relname))
        .load(connection)?)
}

/// Read each stored row's transaction version under its declared key with `versions`.
fn stored(connection: &mut PgConnection, versions: &str) -> Result<BTreeMap<String, String>> {
    // The case supplies the relation and row key at runtime.
    Ok(diesel::sql_query(versions)
        .load::<StoredRow>(connection)?
        .into_iter()
        .map(|row| (row.key, row.version))
        .collect())
}

/// Take the caller's role and settings for the current transaction.
fn act_as(connection: &mut PgConnection, caller: &Caller) -> Result<()> {
    connection.batch_execute(&format!("SET LOCAL ROLE {}", identifier(&caller.role)))?;
    for (name, value) in &caller.settings {
        diesel::select(set_config(name, value, true)).get_result::<String>(connection)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sql_traits::parity::Config;

    use super::*;

    /// Only a `server_version_num` of the 18 series is a cluster the fixtures were recorded on.
    #[test]
    fn a_cluster_other_than_postgres_18_is_refused() {
        assert!(postgres_18("180001").is_ok());
        for version in ["170004", "190000", "18", "not a number"] {
            let error = postgres_18(version).expect_err(version);
            assert!(error.to_string().contains(version), "{error}");
        }
    }

    /// A connection holding temporary `resources` rows and two views over them, one renaming
    /// its key and one computing it.
    fn resources() -> Result<PgConnection> {
        let mut connection = PgConnection::establish(&std::env::var("DATABASE_URL")?)?;
        connection.batch_execute(
            "CREATE TEMP TABLE resources (id INTEGER PRIMARY KEY, code TEXT UNIQUE NOT NULL, parent_id INTEGER NOT NULL);
            CREATE TEMP VIEW resource_moves AS SELECT code AS resource, parent_id FROM resources WHERE parent_id > 0;
            CREATE TEMP VIEW resource_codes AS SELECT upper(code) AS resource, parent_id FROM resources;
            INSERT INTO resources VALUES (1, 'a', 1), (2, 'b', 1), (3, 'c', 0);",
        )?;
        Ok(connection)
    }

    /// The measured view keyed on `resource`, written by the table owner.
    fn probe(view: &str) -> (Table, Caller) {
        let table = Table {
            name: view.into(),
            key: vec!["resource".into()],
            columns: vec!["resource".into(), "parent_id".into()],
        };
        let caller = Caller {
            name: "owner".into(),
            role: "postgres".into(),
            settings: BTreeMap::new(),
        };
        (table, caller)
    }

    /// A write through a view renaming its key counts the row it moves out of the view as changed.
    #[test]
    fn view_write_counts_rows_moved_out() -> Result<()> {
        let mut connection = resources()?;
        let (table, caller) = probe("resource_moves");
        let outcome = write(
            &mut connection,
            &table,
            &caller,
            "UPDATE resource_moves SET parent_id = 0 WHERE resource = 'a'",
        )?;
        assert!(
            matches!(outcome, Outcome::Applied(keys) if keys == BTreeSet::from(["a".to_owned()]))
        );
        Ok(())
    }

    /// A write through views whose owner may update only the moved column, the measured one
    /// over another, counts the row it moves out of the view as changed.
    #[test]
    fn owner_rights_view_write_counts_rows_moved_out() -> Result<()> {
        let (table, caller) = probe("resource_moves");
        let case = Case {
            name: "owner_rights_view".into(),
            schema: "CREATE ROLE view_key_owner NOLOGIN;
                CREATE TABLE resources (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL);
                GRANT SELECT, UPDATE (parent_id) ON resources TO view_key_owner;
                CREATE VIEW resource_parents AS SELECT id, parent_id FROM resources WHERE parent_id > 0;
                CREATE VIEW resource_moves AS SELECT id AS resource, parent_id FROM resource_parents;
                ALTER VIEW resource_parents OWNER TO view_key_owner;
                ALTER VIEW resource_moves OWNER TO view_key_owner;"
                .into(),
            seed: "INSERT INTO resources VALUES (1, 1), (2, 1);".into(),
            config: Config {
                settings: None,
                tables: vec![table],
                callers: vec![caller],
                writes: Vec::new(),
            },
        };
        let mut database = Database::seeded(&std::env::var("DATABASE_URL")?, &case)?;
        let outcome = write(
            database.connection(),
            &case.config.tables[0],
            &case.config.callers[0],
            "UPDATE resource_moves SET parent_id = 0 WHERE resource = 1",
        )?;
        assert!(
            matches!(outcome, Outcome::Applied(keys) if keys == BTreeSet::from(["1".to_owned()]))
        );
        Ok(())
    }

    /// A case the cluster or PostgreSQL refuses fails naming the case and why, drops the
    /// roles it created, and keeps a role the cluster already held.
    #[test]
    fn a_refused_case_names_itself_and_leaves_nothing_behind() -> Result<()> {
        let url = std::env::var("DATABASE_URL")?;
        let mut admin = PgConnection::establish(&url)?;
        let process = std::process::id();
        let taken = format!("refused_taken_{process}");
        let created = format!("refused_created_{process}");
        admin.batch_execute(&format!("CREATE ROLE {} NOLOGIN", identifier(&taken)))?;
        let refusal = |schema: String, seed: &str| -> Result<String> {
            let case = Case {
                name: "refused".into(),
                schema,
                seed: seed.into(),
                config: Config {
                    settings: None,
                    tables: Vec::new(),
                    callers: Vec::new(),
                    writes: Vec::new(),
                },
            };
            let error = Database::seeded(&url, &case)
                .err()
                .context("The cluster accepted a refused case")?;
            Ok(format!("{error:#}"))
        };
        let table =
            format!("CREATE ROLE {created} NOLOGIN; CREATE TABLE t (id INTEGER PRIMARY KEY);");
        let answers = [
            refusal(format!("CREATE ROLE {taken} NOLOGIN;"), "SELECT 1;"),
            refusal("CREATE TABLE (".into(), "SELECT 1;"),
            refusal(format!("{table} SELECT no_such_function();"), "SELECT 1;"),
            refusal(table, "INSERT INTO t VALUES ('not an integer');"),
        ];
        admin.batch_execute(&format!("DROP ROLE {}", identifier(&taken)))?;
        let expected = [
            "The cluster already holds a role refused creates",
            "Parsing the roles refused creates",
            "Applying the schema of refused",
            "Applying the seed of refused",
        ];
        for (answer, expected) in answers.into_iter().zip(expected) {
            let answer = answer?;
            assert!(answer.contains(expected), "{answer}");
        }
        let left = pg_roles::table
            .filter(pg_roles::rolname.eq(&created))
            .count()
            .get_result::<i64>(&mut admin)?;
        assert_eq!(left, 0);
        Ok(())
    }

    /// A view key no column of the written table holds fails the write instead of naming rows.
    #[test]
    fn computed_view_key_is_an_error() -> Result<()> {
        let mut connection = resources()?;
        let (table, caller) = probe("resource_codes");
        let error = write(
            &mut connection,
            &table,
            &caller,
            "UPDATE resource_codes SET parent_id = 0 WHERE resource = 'A'",
        )
        .err()
        .context("A computed view key named rows")?;
        let error = format!("{error:#}");
        assert!(
            error.contains(r#"Resolving what key column resource of view "resource_codes" writes"#),
            "{error}"
        );
        Ok(())
    }
}
