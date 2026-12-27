//! connetto's demo deployment, composed and translated the way connetto does.

use anyhow::Result;
use connetto_core::schema::ACTING_ROLE_FUNCTION;
use connetto_demo_deployment::{POLICIES_SQL, READER_ROLE, ROLES_SQL, SCHEMA_SQL};
use connetto_translate::{KindRoles, UnsetSettings};
use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_traits::prelude::Deployment;

/// Kept equal to connetto-server's `DEFAULT_SCHEMAS`.
pub(crate) const SCHEMAS: &[&str] = &["public", "authz", "authz_private", "authz_write"];

/// The demo's catalog as connetto's server reads it: connetto-schema's core, the schema
/// with the bot registry connetto appends, the roles the core does not create, the
/// policies, and the cap policies connetto adds over the demo's own tables, each document
/// ending in its own `;`.
pub(crate) fn schema() -> Result<String> {
    let core = connetto_schema::SQL.trim_end();
    let cap = connetto_translate::cap_policies(SCHEMA_SQL, POLICIES_SQL)?;
    let registry = connetto_translate::with_registry(SCHEMA_SQL);
    let roles = connetto_translate::roles_beside(core, ROLES_SQL)?;
    Ok([
        core,
        registry.as_str(),
        roles.as_str(),
        POLICIES_SQL,
        cap.as_str(),
    ]
    .join("\n"))
}

/// The deployment connetto gives both translators, logging in as the reader role and
/// acting as the demo's kind roles, with both caller settings always bound as the demo
/// declares them.
pub(crate) fn deployment() -> Result<Deployment> {
    Ok(connetto_translate::deployment::<String>(
        READER_ROLE,
        KindRoles::defaults(),
        UnsetSettings::ALWAYS_BOUND,
    )?)
}

/// The options connetto translates the replica under, each connection answering its acting
/// role through [`ACTING_ROLE_FUNCTION`].
pub(crate) fn replica_options() -> Result<Pg2SqliteOptions> {
    Ok(connetto_translate::query_options::<String>(
        READER_ROLE,
        KindRoles::defaults(),
        UnsetSettings::ALWAYS_BOUND,
    )?
    .with_runtime_role_function(ACTING_ROLE_FUNCTION))
}
