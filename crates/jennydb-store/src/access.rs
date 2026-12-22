//! Access rules and principals (SPEC A.16, migration 5).
//!
//! Access rules narrow what the roles of migration 2 allow: who may create branches
//! with which names, and ask for merges into which targets. The database enforces them
//! with triggers, so no client can get around them; this module only manages and reads
//! them. Principals say who a database role is.

use jennydb_core::{Error, ErrorCode};

use crate::error::{from_pg, needs_upgrade};
use crate::{Result, Store};

/// The actions an access rule can cover.
pub const ACTIONS: [&str; 2] = ["branch", "merge"];
/// The kinds of principal.
pub const PRINCIPAL_KINDS: [&str; 3] = ["person", "agent", "service"];

/// One access rule: members of `grantee` may do `action` on names `pattern` covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessRule {
    pub id: i64,
    pub grantee: String,
    pub action: String,
    pub pattern: String,
    pub note: Option<String>,
    pub granted_by: String,
    pub granted_at_ms: i64,
    pub revoked_by: Option<String>,
    pub revoked_at_ms: Option<i64>,
}

/// Who a database role is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub role: String,
    pub display_name: String,
    /// person, agent or service.
    pub kind: String,
    pub contact: Option<String>,
    /// The role answerable for this one.
    pub responsible: Option<String>,
    pub updated_by: String,
    pub updated_at_ms: i64,
}

/// What a role may do under the access rules: `None` when no rule limits the action.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Allowed {
    pub branch: Option<Vec<String>>,
    pub merge: Option<Vec<String>>,
}

/// Maps errors of statements that need migration 5.
fn missing(e: &tokio_postgres::Error) -> Error {
    if e.code()
        .is_some_and(|c| matches!(c.code(), "42P01" | "42883"))
    {
        return needs_upgrade("access rules and principals", 5);
    }
    from_pg(e)
}

/// `'*'`, an exact branch name, or a prefix ending in `/*`.
pub fn check_pattern(pattern: &str) -> Result<()> {
    let name = pattern.strip_suffix("/*").unwrap_or(pattern);
    let ok =
        pattern == "*" || (pattern.len() <= 255 && crate::branch::check_ref_name(name).is_ok());
    if ok {
        Ok(())
    } else {
        Err(Error::invalid_argument(
            "pattern",
            format_args!(
                "'{}' must be '*', a branch name like 'main', or a prefix like 'teams/a/*'",
                pattern.chars().take(80).collect::<String>()
            ),
        ))
    }
}

fn check_action(action: &str) -> Result<()> {
    if ACTIONS.contains(&action) {
        Ok(())
    } else {
        Err(Error::invalid_argument(
            "action",
            format_args!(
                "'{}' must be 'branch' (create branches) or 'merge' (ask for merges into a target)",
                action.chars().take(40).collect::<String>()
            ),
        ))
    }
}

/// The length limits of migration 5, checked here so that a mistake is named.
fn check_length(field: &str, text: &str, min: usize, max: usize) -> Result<()> {
    if (min..=max).contains(&text.chars().count()) {
        Ok(())
    } else {
        Err(Error::invalid_argument(
            field,
            format_args!("must be {min} to {max} characters long"),
        ))
    }
}

fn no_role(role: &str, or: &str) -> Error {
    Error::new(
        ErrorCode::InvalidArgument,
        format!("There is no database role named '{role}'."),
        format!(
            "Name an existing role, such as a team's group role or jennydb_agent{or}. \
             Roles are made with CREATE ROLE."
        ),
    )
}

const RULE_COLUMNS: &str = "id, grantee, action, pattern, note, granted_by, \
     (extract(epoch FROM granted_at) * 1000)::bigint, revoked_by, \
     (extract(epoch FROM revoked_at) * 1000)::bigint";

fn rule_from(row: &tokio_postgres::Row) -> AccessRule {
    AccessRule {
        id: row.get(0),
        grantee: row.get(1),
        action: row.get(2),
        pattern: row.get(3),
        note: row.get(4),
        granted_by: row.get(5),
        granted_at_ms: row.get(6),
        revoked_by: row.get(7),
        revoked_at_ms: row.get(8),
    }
}

const PRINCIPAL_COLUMNS: &str = "role, display_name, kind, contact, responsible, updated_by, \
     (extract(epoch FROM updated_at) * 1000)::bigint";

fn principal_from(row: &tokio_postgres::Row) -> Principal {
    Principal {
        role: row.get(0),
        display_name: row.get(1),
        kind: row.get(2),
        contact: row.get(3),
        responsible: row.get(4),
        updated_by: row.get(5),
        updated_at_ms: row.get(6),
    }
}

impl Store {
    /// The access rules, oldest first; revoked ones too when asked.
    pub async fn access_rules(&self, include_revoked: bool) -> Result<Vec<AccessRule>> {
        let client = self.client().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {RULE_COLUMNS} FROM jennydb.access_rules \
                     WHERE $1 OR revoked_at IS NULL ORDER BY id"
                ),
                &[&include_revoked],
            )
            .await
            .map_err(|e| missing(&e))?;
        Ok(rows.iter().map(rule_from).collect())
    }

    /// Adds a rule. Needs the admin role (or the schema owner). The grantee must be an
    /// existing role, or `public`.
    pub async fn grant_access(
        &self,
        grantee: &str,
        action: &str,
        pattern: &str,
        note: Option<&str>,
    ) -> Result<AccessRule> {
        check_action(action)?;
        check_pattern(pattern)?;
        check_length("note", note.unwrap_or(""), 0, 1000)?;
        let client = self.client().await?;
        let exists: bool = client
            .query_one(
                "SELECT $1 = 'public' OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1)",
                &[&grantee],
            )
            .await
            .map_err(|e| from_pg(&e))?
            .get(0);
        if !exists {
            return Err(no_role(grantee, ", or 'public' for everyone"));
        }
        let row = client
            .query_one(
                &format!(
                    "INSERT INTO jennydb.access_rules (grantee, action, pattern, note) \
                     VALUES ($1, $2, $3, $4) RETURNING {RULE_COLUMNS}"
                ),
                &[&grantee, &action, &pattern, &note],
            )
            .await
            .map_err(|e| missing(&e))?;
        Ok(rule_from(&row))
    }

    /// Revokes a rule. The rule is kept, marked with who revoked it and when.
    pub async fn revoke_access(&self, id: i64) -> Result<AccessRule> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                &format!(
                    "UPDATE jennydb.access_rules SET revoked_at = now() \
                     WHERE id = $1 AND revoked_at IS NULL RETURNING {RULE_COLUMNS}"
                ),
                &[&id],
            )
            .await
            .map_err(|e| missing(&e))?;
        row.as_ref().map(rule_from).ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidArgument,
                format!("There is no active access rule {id}."),
                "List the rules with `jennydb access list`.",
            )
        })
    }

    /// Whether `role` may do `action` on `name` under the rules.
    pub async fn allowed(&self, role: &str, action: &str, name: &str) -> Result<bool> {
        check_action(action)?;
        let client = self.client().await?;
        let row = client
            .query_one(
                "SELECT jennydb.allowed($1, $2, $3)",
                &[&role, &action, &name],
            )
            .await
            .map_err(|e| match e.code() {
                Some(c) if c.code() == "42704" => no_role(role, ""),
                _ => missing(&e),
            })?;
        Ok(row.get(0))
    }

    /// What the current user may do under the rules. Before migration 5, nothing is
    /// limited.
    pub async fn my_access(&self) -> Result<Allowed> {
        let client = self.client().await?;
        let rows = match client
            .query(
                "SELECT a.action, \
                        NOT EXISTS (SELECT 1 FROM jennydb.access_rules r \
                                    WHERE r.action = a.action AND r.revoked_at IS NULL) \
                        OR EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname = 'jennydb' \
                                   AND pg_catalog.pg_has_role(jennydb.caller(), n.nspowner, 'MEMBER')) \
                        OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles g WHERE g.rolname = 'jennydb_admin' \
                                   AND pg_catalog.pg_has_role(jennydb.caller(), g.oid, 'MEMBER')), \
                        ARRAY(SELECT jennydb.allowed_patterns(jennydb.caller(), a.action)) \
                 FROM unnest(ARRAY['branch', 'merge']) AS a(action)",
                &[],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.code().is_some_and(|c| matches!(c.code(), "42P01" | "42883")) => {
                return Ok(Allowed::default());
            }
            Err(e) => return Err(from_pg(&e)),
        };
        let mut allowed = Allowed::default();
        for row in rows {
            let unlimited: bool = row.get(1);
            let patterns: Option<Vec<String>> = (!unlimited).then(|| row.get(2));
            match row.get::<_, &str>(0) {
                "branch" => allowed.branch = patterns,
                _ => allowed.merge = patterns,
            }
        }
        Ok(allowed)
    }

    /// Says who a role is, replacing what was said before. Needs the admin role.
    pub async fn set_principal(
        &self,
        role: &str,
        display_name: &str,
        kind: &str,
        contact: Option<&str>,
        responsible: Option<&str>,
    ) -> Result<Principal> {
        if !PRINCIPAL_KINDS.contains(&kind) {
            return Err(Error::invalid_argument(
                "kind",
                "must be 'person', 'agent' or 'service'",
            ));
        }
        if display_name.trim().is_empty() {
            return Err(Error::invalid_argument("name", "must not be empty"));
        }
        check_length("role", role, 1, 63)?;
        check_length("name", display_name.trim(), 1, 200)?;
        check_length("contact", contact.unwrap_or(""), 0, 200)?;
        check_length("responsible", responsible.unwrap_or(""), 0, 63)?;
        let client = self.client().await?;
        let row = client
            .query_one(
                &format!(
                    "INSERT INTO jennydb.principals (role, display_name, kind, contact, responsible) \
                     VALUES ($1, $2, $3, $4, $5) \
                     ON CONFLICT (role) DO UPDATE SET display_name = EXCLUDED.display_name, \
                       kind = EXCLUDED.kind, contact = EXCLUDED.contact, \
                       responsible = EXCLUDED.responsible \
                     RETURNING {PRINCIPAL_COLUMNS}"
                ),
                &[&role, &display_name.trim(), &kind, &contact, &responsible],
            )
            .await
            .map_err(|e| missing(&e))?;
        Ok(principal_from(&row))
    }

    /// Forgets who a role is. Returns whether there was anything to forget.
    pub async fn remove_principal(&self, role: &str) -> Result<bool> {
        let client = self.client().await?;
        let n = client
            .execute("DELETE FROM jennydb.principals WHERE role = $1", &[&role])
            .await
            .map_err(|e| missing(&e))?;
        Ok(n > 0)
    }

    /// Every principal, by role.
    pub async fn principals(&self) -> Result<Vec<Principal>> {
        let client = self.client().await?;
        let rows = client
            .query(
                &format!("SELECT {PRINCIPAL_COLUMNS} FROM jennydb.principals ORDER BY role"),
                &[],
            )
            .await
            .map_err(|e| missing(&e))?;
        Ok(rows.iter().map(principal_from).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for good in ["*", "main", "teams/a/*", "teams/a/main", "runs/*"] {
            assert!(check_pattern(good).is_ok(), "{good}");
        }
        for bad in ["", "/*", "teams/*/x", "teams//*", "a b", "teams/a*", "**"] {
            assert!(check_pattern(bad).is_err(), "{bad}");
        }
        assert!(check_action("branch").is_ok());
        assert!(check_action("delete").is_err());
    }
}
