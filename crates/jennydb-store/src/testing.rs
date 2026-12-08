//! Helpers for integration tests: a throwaway database (and login roles) per test, on
//! the server named by `JENNYDB_TEST_URL`.
//!
//! The test user must be allowed to create databases and roles (the user of the
//! Postgres started by `docker compose up -d` is).
//!
//! When Postgres is unreachable the helpers panic, because the interfaces must be
//! tested against a real Postgres. Set `JENNYDB_SKIP_PG=1` to skip instead.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio_postgres::config::Host;

use crate::Store;
use crate::conn::ConnSpec;

impl Store {
    /// Runs several statements with the simple query protocol (so `BEGIN; ...; COMMIT;`
    /// works as one unit). For tests that act as a particular database role.
    pub async fn batch_for_tests(&self, sql: &str) -> Result<(), tokio_postgres::Error> {
        let client = self.client().await.expect("connection");
        let result = client.batch_execute(sql).await;
        if result.is_err() {
            // Leave no open transaction behind on the pooled connection.
            let _ = client.batch_execute("ROLLBACK").await;
        }
        result
    }
}

/// A database that exists for one test.
pub struct TestDb {
    admin: Store,
    spec: ConnSpec,
    pub name: String,
    roles: Vec<String>,
}

fn unique(prefix: &str) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{nanos:x}_{n}", std::process::id())
}

/// Quotes a value for a keyword-form connection string.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

impl TestDb {
    /// Creates an empty database. Returns `None` when Postgres is unreachable and
    /// `JENNYDB_SKIP_PG=1` is set.
    pub async fn create() -> Option<TestDb> {
        let url = std::env::var("JENNYDB_TEST_URL").expect("JENNYDB_TEST_URL is not set");
        let spec =
            ConnSpec::parse(&url).expect("JENNYDB_TEST_URL is not a valid connection string");
        let admin = match Store::connect_spec(spec.clone()).await {
            Ok(store) => store,
            Err(e) => {
                if std::env::var("JENNYDB_SKIP_PG").as_deref() == Ok("1") {
                    eprintln!(
                        "SKIPPED: Postgres unreachable and JENNYDB_SKIP_PG=1 ({})",
                        e.message
                    );
                    return None;
                }
                panic!(
                    "cannot reach Postgres at JENNYDB_TEST_URL: {}\n\
                     start it with `docker compose up -d`, or set JENNYDB_SKIP_PG=1 to skip",
                    e.message
                );
            }
        };
        let name = unique("jennydb_test");
        let client = admin.client().await.expect("admin connection");
        // template0: creating from template1 fails while another test is connected to it.
        client
            .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
            .await
            .expect("create test database");
        Some(TestDb {
            admin,
            spec,
            name,
            roles: Vec::new(),
        })
    }

    fn spec_for(&self, user: Option<(&str, &str)>) -> ConnSpec {
        let mut spec = self.spec.clone();
        spec.config.dbname(&self.name);
        if let Some((name, password)) = user {
            spec.config.user(name);
            spec.config.password(password);
        }
        spec
    }

    /// Connects to the test database as the test admin user.
    pub async fn store(&self) -> Store {
        Store::connect_spec(self.spec_for(None))
            .await
            .expect("connect to test database")
    }

    /// Connects to the test database as a role made by [`TestDb::create_login_role`].
    pub async fn store_as(&self, role: &str) -> Store {
        Store::connect_spec(self.spec_for(Some((role, role))))
            .await
            .expect("connect as test role")
    }

    /// A keyword-form connection string for the test database, for tests that start
    /// the command line. `role`: a role made by [`TestDb::create_login_role`].
    pub fn conn_string(&self, role: Option<&str>) -> String {
        let spec = self.spec_for(role.map(|r| (r, r)));
        let config = &spec.config;
        let mut parts = Vec::new();
        if let Some(host) = config.get_hosts().first() {
            let host = match host {
                Host::Tcp(name) => name.clone(),
                #[allow(unreachable_patterns)]
                other => match other {
                    #[cfg(unix)]
                    Host::Unix(path) => path.display().to_string(),
                    _ => unreachable!("unknown host kind"),
                },
            };
            parts.push(format!("host={}", quote(&host)));
        }
        if let Some(port) = config.get_ports().first() {
            parts.push(format!("port={port}"));
        }
        if let Some(user) = config.get_user() {
            parts.push(format!("user={}", quote(user)));
        }
        if let Some(password) = config.get_password() {
            parts.push(format!(
                "password={}",
                quote(&String::from_utf8_lossy(password))
            ));
        }
        parts.push(format!("dbname={}", quote(&self.name)));
        parts.push(format!("sslmode={}", spec.tls.as_str()));
        parts.join(" ")
    }

    /// Runs SQL on the test database as the test admin user.
    pub async fn admin_sql(&self, sql: &str) {
        let store = self.store().await;
        let client = store.client().await.expect("admin connection");
        client
            .batch_execute(sql)
            .await
            .unwrap_or_else(|e| panic!("admin SQL failed: {e}\n{sql}"));
    }

    /// Creates a login role with a unique name (its password is its name) and the given
    /// attributes, e.g. `"IN ROLE jennydb_agent"` or `"CREATEROLE"`. Roles belong to
    /// the whole server, so the role is dropped again by [`TestDb::drop`].
    pub async fn create_login_role(&mut self, prefix: &str, attributes: &str) -> String {
        let role = unique(prefix);
        let client = self.admin.client().await.expect("admin connection");
        client
            .batch_execute(&format!(
                "CREATE ROLE {role} LOGIN PASSWORD '{role}' {attributes}"
            ))
            .await
            .expect("create test role");
        self.roles.push(role.clone());
        role
    }

    /// Makes `role` the owner of the test database.
    pub async fn give_database_to(&self, role: &str) {
        let client = self.admin.client().await.expect("admin connection");
        client
            .batch_execute(&format!("ALTER DATABASE {} OWNER TO {role}", self.name))
            .await
            .expect("change database owner");
    }

    /// Runs one query on the test database as the admin and returns the rows.
    pub async fn query(&self, sql: &str) -> Vec<tokio_postgres::Row> {
        let store = self.store().await;
        let client = store.client().await.expect("admin connection");
        client
            .query(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("query failed: {e}\n{sql}"))
    }

    /// Runs several statements as the admin that are expected to fail; returns the error.
    pub async fn execute_as_admin_batch_expect_err(&self, sql: &str) -> tokio_postgres::Error {
        let store = self.store().await;
        store
            .batch_for_tests(sql)
            .await
            .expect_err("statements should fail")
    }

    /// Runs a statement as the admin that is expected to fail, and returns the error.
    pub async fn execute_as_admin_expect_err(&self, sql: &str) -> tokio_postgres::Error {
        let store = self.store().await;
        let client = store.client().await.expect("admin connection");
        client
            .execute(sql, &[])
            .await
            .expect_err("statement should fail")
    }

    /// A dedicated connection to the test database, as `role` or as the admin, for tests
    /// that keep a transaction open across several statements.
    pub async fn connection(&self, role: Option<&str>) -> deadpool_postgres::Object {
        let store = match role {
            Some(role) => self.store_as(role).await,
            None => self.store().await,
        };
        store.client().await.expect("connection")
    }

    /// Runs a query as `role` that returns one boolean.
    pub async fn query_as(&self, role: &str, sql: &str) -> bool {
        let store = self.store_as(role).await;
        let client = store.client().await.expect("role connection");
        client
            .query_one(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("query failed: {e}\n{sql}"))
            .get(0)
    }

    /// Runs one statement as `role` and returns the number of rows affected.
    pub async fn execute_as(&self, role: &str, sql: &str) -> Result<u64, tokio_postgres::Error> {
        let store = self.store_as(role).await;
        let client = store.client().await.expect("role connection");
        client.execute(sql, &[]).await
    }

    /// Drops the database and the roles created for it.
    pub async fn drop(self) {
        let client = self.admin.client().await.expect("admin connection");
        let _ = client
            .batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            ))
            .await;
        for role in &self.roles {
            let _ = client
                .batch_execute(&format!("DROP ROLE IF EXISTS {role}"))
                .await;
        }
    }
}
