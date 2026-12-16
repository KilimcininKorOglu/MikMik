use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use futures_util::FutureExt;

use super::check::log;
use super::pg::{self, Param, PgError};

#[derive(Clone, Debug)]
pub struct StoreError {
    pub message: String,
    pub code: Option<String>,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<PgError> for StoreError {
    fn from(error: PgError) -> Self {
        StoreError { message: error.message, code: error.code }
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

pub trait Store: Send + Sync {
    fn set(&self, key: &str, value: &str, ttl_seconds: f64) -> BoxFuture<'_, StoreResult<()>>;
    fn get(&self, key: &str) -> BoxFuture<'_, StoreResult<Option<String>>>;
    fn set_if_unchanged(&self, key: &str, old: &str, new: &str, ttl_seconds: f64) -> BoxFuture<'_, StoreResult<bool>>;
    fn del(&self, key: &str) -> BoxFuture<'_, StoreResult<()>>;
    fn incr(&self, key: &str, window_seconds: f64) -> BoxFuture<'_, StoreResult<i64>>;
    fn close(&self);
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub audit_retention_days: Option<f64>,
    pub max_connections: usize,
    pub connect_timeout_seconds: f64,
    pub username: Option<String>,
    pub password: Option<String>,
    pub spend_retention_months: Option<f64>,
    pub identity_retention_days: Option<f64>,
}

pub struct Postgres {
    pool: Arc<pg::Pool>,
    running: Arc<AtomicBool>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

const MIGRATION_LOCK: i64 = 6775156;

const MIGRATIONS: &[&[&str]] = &[
    &[
        "CREATE TABLE kv (\n                key        TEXT PRIMARY KEY,\n                value      TEXT NOT NULL,\n                expires_at TIMESTAMPTZ\n              )",
        "CREATE INDEX kv_expires_at ON kv (expires_at)\n                       WHERE expires_at IS NOT NULL",
    ],
    &[
        "CREATE TABLE spend_limits (\n                id          TEXT PRIMARY KEY,\n                scope_type  TEXT NOT NULL\n                            CHECK (scope_type IN ('user', 'rbac_group', 'organization')),\n                scope_id    TEXT NOT NULL DEFAULT '',\n                amount      BIGINT,\n                period      TEXT NOT NULL DEFAULT 'monthly'\n                            CHECK (period IN ('daily', 'weekly', 'monthly')),\n                currency    TEXT NOT NULL DEFAULT 'USD'\n                            CHECK (currency = 'USD'),\n                created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),\n                updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),\n                created_by  TEXT\n              )",
        "CREATE UNIQUE INDEX spend_limits_scope\n                       ON spend_limits (scope_type, scope_id, period)",
        "\n                CREATE OR REPLACE FUNCTION caps_by_period(p_principal text, p_groups text[], p_mode text)\n                RETURNS TABLE(period text, amount bigint, scope_type text, scope_id text, id text)\n                LANGUAGE sql STABLE AS $$\n                  SELECT DISTINCT ON (period) period, amount, scope_type, scope_id, id\n                  FROM spend_limits\n                  WHERE (scope_type = 'user' AND scope_id = p_principal)\n                     OR (scope_type = 'rbac_group' AND scope_id = ANY(p_groups))\n                     OR scope_type = 'organization'\n                  -- The sort order IS the precedence (DISTINCT ON keeps the\n                  -- first row). User beats group beats org. Within that, the\n                  -- boolean-equals on the next line isn't a typo: it sorts a\n                  -- real cap ahead of \"unlimited\" when mode is 'min', and the\n                  -- other way for 'max' (or anything else). Then the smallest\n                  -- or largest group cap wins.\n                  ORDER BY period,\n                    CASE scope_type WHEN 'user' THEN 0 WHEN 'rbac_group' THEN 1 ELSE 2 END,\n                    (amount IS NULL) = (p_mode = 'min'),\n                    CASE WHEN scope_type = 'rbac_group'\n                         THEN CASE WHEN p_mode = 'min' THEN amount ELSE -amount END END,\n                    id\n                $$",
    ],
    &[
        "CREATE TABLE admin_audit (\n                id      BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n                at      TIMESTAMPTZ NOT NULL DEFAULT now(),\n                actor   TEXT NOT NULL,\n                action  TEXT NOT NULL,\n                target  TEXT NOT NULL,\n                before  JSONB,\n                after   JSONB,\n                reason  TEXT\n              )",
        "CREATE INDEX admin_audit_at ON admin_audit (at)",
    ],
    &[
        "CREATE TABLE spend (\n                principal  TEXT NOT NULL,\n                period     TEXT NOT NULL,  -- bucket key: YYYY-MM | YYYY-MM-DD | YYYY-Www\n                cents      DOUBLE PRECISION NOT NULL DEFAULT 0,\n                updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),\n                PRIMARY KEY (principal, period)\n              )",
        "CREATE INDEX spend_updated_at ON spend (updated_at)",
    ],
    &[
        "CREATE TABLE principal_emails (\n                principal  TEXT PRIMARY KEY,\n                email      TEXT,\n                name       TEXT,\n                groups     JSONB,\n                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()\n              )",
        "CREATE INDEX principal_emails_updated_at ON principal_emails (updated_at)",
    ],
    &["CREATE INDEX spend_period_cents\n                       ON spend (period, cents DESC, principal)"],
    &[
        "SET LOCAL lock_timeout = '1s'",
        "ALTER TABLE spend_limits\n                ADD COLUMN pooled_limit_enabled BOOLEAN NOT NULL DEFAULT false,\n                ADD COLUMN pooled_monthly_credit_limit BIGINT,\n                ADD CONSTRAINT spend_limits_pooled_requires_limit\n                  CHECK (NOT pooled_limit_enabled OR pooled_monthly_credit_limit IS NOT NULL),\n                ADD CONSTRAINT spend_limits_pooled_amount_requires_group\n                  CHECK (pooled_monthly_credit_limit IS NULL\n                         OR (scope_type = 'rbac_group' AND period = 'monthly'))",
        "CREATE TABLE pooled_spend (\n                rbac_group_id TEXT NOT NULL,\n                period        TEXT NOT NULL,  -- YYYY-MM\n                cents         DOUBLE PRECISION NOT NULL DEFAULT 0,\n                updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),\n                PRIMARY KEY (rbac_group_id, period)\n              )",
    ],
    &["CREATE TABLE principal_groups (\n                day        TEXT NOT NULL,  -- YYYY-MM-DD\n                principal  TEXT NOT NULL,\n                groups     JSONB NOT NULL,\n                PRIMARY KEY (day, principal)\n              )"],
];

async fn migrate(pool: &Arc<pg::Pool>) -> Result<(), PgError> {
    let mut conn = pool.reserve().await?;
    log("info", "waiting for migration lock (another replica may be migrating; check pg_locks for key 6775156 if this persists)");
    conn.query("SELECT pg_advisory_lock($1)", &[Param::from(MIGRATION_LOCK)]).await?;
    let result = async {
        conn.simple("CREATE TABLE IF NOT EXISTS _migrations (\n        version    INTEGER PRIMARY KEY,\n        applied_at TIMESTAMPTZ NOT NULL DEFAULT now()\n      )").await?;
        let current = conn.simple("SELECT coalesce(max(version), 0) AS v FROM _migrations").await?;
        let mut version: usize = current.get(0, "v").and_then(|v| v.parse().ok()).unwrap_or(0);
        loop {
            version += 1;
            let Some(statements) = MIGRATIONS.get(version - 1) else { break };
            conn.simple("BEGIN").await?;
            let applied = async {
                for statement in *statements {
                    if let Err(error) = conn.simple(statement).await {
                        if version == 7 && error.code.as_deref() == Some("55P03") {
                            log("error", "migration 7 could not lock the spend_limits table within 1s: another session holds a lock on it (a backup, a long query, or a session idle in a transaction; see pg_locks). Nothing was changed. Start the gateway again once the lock is gone");
                        }
                        return Err(error);
                    }
                }
                conn.query("INSERT INTO _migrations (version) VALUES ($1)", &[Param::from(version as i64)]).await?;
                Ok(())
            }
            .await;
            match applied {
                Ok(()) => conn.simple("COMMIT").await.map(|_| ())?,
                Err(error) => {
                    let _ = conn.simple("ROLLBACK").await;
                    return Err(error);
                }
            }
            log("info", &format!("migration {version} applied"));
        }
        Ok(())
    }
    .await;
    let unlocked = conn.query("SELECT pg_advisory_unlock($1)", &[Param::from(MIGRATION_LOCK)]).await;
    result.and(unlocked.map(|_| ()))
}

fn version_warning(number: f64) -> Option<String> {
    if !number.is_finite() || number >= 110000.0 {
        return None;
    }
    let major = (number / 1e4).floor();
    Some(format!("Postgres {major} is below the supported floor (11) \u{2014} upgrade; PostgreSQL {major} is past upstream end-of-life"))
}

const AUDIT_RETENTION_DAYS: f64 = 365.0;
const SPEND_RETENTION_MONTHS: f64 = 13.0;
const IDENTITY_RETENTION_DAYS: f64 = 90.0;
const SWEEP_BATCH: i64 = 10000;

impl Postgres {
    pub async fn connect(url: &str, options: &Options) -> Result<Postgres, PgError> {
        let config = pg::parse_url(url, options.username.as_deref(), options.password.as_deref(), options.connect_timeout_seconds, options.max_connections)?;
        let pool = pg::Pool::new(config);
        if let Err(error) = migrate(&pool).await {
            pool.close().await;
            return Err(error);
        }
        let running = Arc::new(AtomicBool::new(true));
        let store = Postgres { pool: pool.clone(), running: running.clone(), tasks: Mutex::new(Vec::new()) };
        let version_pool = pool.clone();
        let version_running = running.clone();
        let mut tasks = vec![tokio::spawn(async move {
            if let Ok(rows) = version_pool.query("SHOW server_version_num", &[]).await {
                let number = rows.get(0, "server_version_num").and_then(|text| text.parse::<f64>().ok()).unwrap_or(f64::NAN);
                if let Some(warning) = version_warning(number).filter(|_| version_running.load(Ordering::SeqCst)) {
                    log("warn", &warning);
                }
            }
        })];
        let sweep_pool = pool.clone();
        let sweep_running = running.clone();
        tasks.push(tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(30000));
            every.tick().await;
            loop {
                every.tick().await;
                expired_sweep(&sweep_pool, &sweep_running).await;
            }
        }));
        let retention = options.clone();
        let retention_pool = pool.clone();
        let retention_running = running.clone();
        tasks.push(tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(3600000));
            loop {
                every.tick().await;
                retention_sweeps(&retention_pool, &retention, &retention_running).await;
            }
        }));
        *store.tasks.lock().unwrap() = tasks;
        Ok(store)
    }

    pub fn pool(&self) -> &Arc<pg::Pool> {
        &self.pool
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    async fn run(&self, sql: &str, params: Vec<Param>) -> StoreResult<pg::Rows> {
        match self.pool.query(sql, &params).await {
            Ok(rows) => Ok(rows),
            Err(error) => {
                if error.message.starts_with("Connection closed") && self.running() {
                    log("warn", &format!("postgres connection closed: {} (repeats logged at most once a minute)", error.message));
                }
                Err(error.into())
            }
        }
    }
}

async fn expired_sweep(pool: &Arc<pg::Pool>, running: &AtomicBool) {
    if let Err(error) = pool.query("DELETE FROM kv WHERE expires_at IS NOT NULL AND expires_at <= now()", &[]).await {
        if running.load(Ordering::SeqCst) {
            log("warn", &format!("kv cleanup failed: {}", error.message));
            if error.code.as_deref() == Some("25006") {
                log("warn", "Postgres is read-only (a standby, or default_transaction_read_only is on), so nothing can be written: new sign-ins fail and spend is not recorded. Make Postgres accept writes, or point store.postgres_url at the node that does. If this line, logged every 30s, goes on after that, restart this gateway replica to drop its old connections");
            }
        }
    }
}

fn sweep_failed(table: &str, error: &PgError, denied_once: &Mutex<std::collections::HashSet<String>>) {
    if error.code.as_deref() == Some("42501") {
        if denied_once.lock().unwrap().insert(table.to_string()) {
            log("warn", &format!("{table} retention sweep failed: the database role lacks DELETE on {table} \u{2014} grant it (see the docs' restricted-role grant list) or rows will outlive their retention window. Warning once."));
        }
        return;
    }
    log("warn", &format!("{table} cleanup failed: {}", error.message));
}

static DENIED: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

async fn sweep(pool: &Arc<pg::Pool>, running: &AtomicBool, table: &str, sql: &str, params: Vec<Param>) {
    for _ in 0..50 {
        if !running.load(Ordering::SeqCst) {
            return;
        }
        let result = async {
            let mut conn = pool.reserve().await?;
            conn.simple("BEGIN").await?;
            let outcome = async {
                conn.simple("SET LOCAL statement_timeout = '30s'").await?;
                conn.query(sql, &params).await
            }
            .await;
            match outcome {
                Ok(rows) => {
                    conn.simple("COMMIT").await?;
                    Ok(rows.len())
                }
                Err(error) => {
                    let _ = conn.simple("ROLLBACK").await;
                    Err(error)
                }
            }
        }
        .await;
        match result {
            Ok(count) if (count as i64) < SWEEP_BATCH => return,
            Ok(_) => {}
            Err(error) => {
                if running.load(Ordering::SeqCst) {
                    sweep_failed(table, &error, &DENIED);
                }
                return;
            }
        }
    }
}

async fn retention_sweeps(pool: &Arc<pg::Pool>, options: &Options, running: &AtomicBool) {
    let audit = options.audit_retention_days.unwrap_or(AUDIT_RETENTION_DAYS);
    let spend = options.spend_retention_months.unwrap_or(SPEND_RETENTION_MONTHS);
    let identity = options.identity_retention_days.unwrap_or(IDENTITY_RETENTION_DAYS);
    let audit_sweep = sweep(
        pool,
        running,
        "admin_audit",
        "DELETE FROM admin_audit WHERE ctid = ANY(ARRAY(\n        SELECT ctid FROM admin_audit\n        WHERE at < now() - make_interval(days => $1)\n        LIMIT $2\n      )) RETURNING 1",
        vec![Param::from(audit), Param::from(SWEEP_BATCH)],
    );
    let spend_sweep = sweep(
        pool,
        running,
        "spend",
        "DELETE FROM spend WHERE ctid = ANY(ARRAY(\n        SELECT ctid FROM spend\n        WHERE updated_at < now() - make_interval(months => $1)\n        LIMIT $2\n      )) AND updated_at < now() - make_interval(months => $3)\n      RETURNING 1",
        vec![Param::from(spend), Param::from(SWEEP_BATCH), Param::from(spend)],
    );
    let pooled_sweep = sweep(
        pool,
        running,
        "pooled_spend",
        "DELETE FROM pooled_spend WHERE ctid = ANY(ARRAY(\n        SELECT ctid FROM pooled_spend\n        WHERE updated_at < now() - make_interval(months => $1)\n        LIMIT $2\n      )) AND updated_at < now() - make_interval(months => $3)\n      RETURNING 1",
        vec![Param::from(spend), Param::from(SWEEP_BATCH), Param::from(spend)],
    );
    let emails_sweep = sweep(
        pool,
        running,
        "principal_emails",
        "DELETE FROM principal_emails WHERE ctid = ANY(ARRAY(\n        SELECT ctid FROM principal_emails\n        WHERE updated_at < now() - make_interval(days => $1)\n        LIMIT $2\n      )) AND updated_at < now() - make_interval(days => $3)\n      RETURNING 1",
        vec![Param::from(identity), Param::from(SWEEP_BATCH), Param::from(identity)],
    );
    let groups_sweep = async {
        sweep(
            pool,
            running,
            "principal_groups",
            "DELETE FROM principal_groups WHERE ctid = ANY(ARRAY(\n        SELECT ctid FROM principal_groups\n        WHERE day < to_char(\n          now() AT TIME ZONE 'UTC' - make_interval(days => $1),\n          'YYYY-MM-DD')\n        LIMIT $2\n      )) RETURNING 1",
            vec![Param::from(identity), Param::from(SWEEP_BATCH)],
        )
        .await;
        sweep(
            pool,
            running,
            "principal_groups",
            "DELETE FROM principal_groups WHERE ctid = ANY(ARRAY(\n          SELECT g.ctid FROM principal_groups g\n          WHERE g.day < to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD')\n            AND NOT EXISTS (\n              SELECT 1 FROM principal_emails e WHERE e.principal = g.principal)\n          LIMIT $1\n        )) RETURNING 1",
            vec![Param::from(SWEEP_BATCH)],
        )
        .await;
    };
    futures_util::join!(audit_sweep, spend_sweep, pooled_sweep, emails_sweep, groups_sweep);
}

impl Store for Postgres {
    fn set(&self, key: &str, value: &str, ttl_seconds: f64) -> BoxFuture<'_, StoreResult<()>> {
        let params = vec![Param::from(key), Param::from(value), Param::from(ttl_seconds), Param::from(value), Param::from(ttl_seconds)];
        async move {
            self.run(
                "\n        INSERT INTO kv (key, value, expires_at)\n        VALUES ($1, $2, now() + make_interval(secs => $3))\n        ON CONFLICT (key) DO UPDATE\n        SET value = $4, expires_at = now() + make_interval(secs => $5)\n      ",
                params,
            )
            .await
            .map(|_| ())
        }
        .boxed()
    }

    fn get(&self, key: &str) -> BoxFuture<'_, StoreResult<Option<String>>> {
        let params = vec![Param::from(key)];
        async move {
            let rows = self.run("\n        SELECT value FROM kv\n        WHERE key = $1 AND (expires_at IS NULL OR expires_at > now())\n      ", params).await?;
            Ok(rows.get(0, "value").map(str::to_string))
        }
        .boxed()
    }

    fn set_if_unchanged(&self, key: &str, old: &str, new: &str, ttl_seconds: f64) -> BoxFuture<'_, StoreResult<bool>> {
        let params = vec![Param::from(new), Param::from(ttl_seconds), Param::from(key), Param::from(old)];
        async move {
            let rows = self
                .run(
                    "\n        UPDATE kv\n        SET value = $1, expires_at = now() + make_interval(secs => $2)\n        WHERE key = $3 AND value = $4\n          AND (expires_at IS NULL OR expires_at > now())\n        RETURNING key\n      ",
                    params,
                )
                .await?;
            Ok(!rows.is_empty())
        }
        .boxed()
    }

    fn del(&self, key: &str) -> BoxFuture<'_, StoreResult<()>> {
        let params = vec![Param::from(key)];
        async move { self.run("DELETE FROM kv WHERE key = $1", params).await.map(|_| ()) }.boxed()
    }

    fn incr(&self, key: &str, window_seconds: f64) -> BoxFuture<'_, StoreResult<i64>> {
        let params = vec![Param::from(key), Param::from(window_seconds), Param::from(window_seconds)];
        async move {
            let rows = self
                .run(
                    "\n        INSERT INTO kv (key, value, expires_at)\n        VALUES ($1, '1', now() + make_interval(secs => $2))\n        ON CONFLICT (key) DO UPDATE SET\n          value = CASE\n            WHEN kv.expires_at IS NOT NULL AND kv.expires_at <= now() THEN '1'\n            ELSE (kv.value::bigint + 1)::text\n          END,\n          expires_at = CASE\n            WHEN kv.expires_at IS NOT NULL AND kv.expires_at <= now()\n              THEN now() + make_interval(secs => $3)\n            ELSE kv.expires_at\n          END\n        RETURNING value\n      ",
                    params,
                )
                .await?;
            Ok(rows.get(0, "value").and_then(|value| value.parse().ok()).unwrap_or(0))
        }
        .boxed()
    }

    fn close(&self) {
        self.running.store(false, Ordering::SeqCst);
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        let pool = self.pool.clone();
        tokio::spawn(async move { pool.close().await });
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cap {
    pub period: String,
    pub cap_cents: String,
    pub scope_type: String,
    pub spent_cents: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pool {
    pub group: String,
    pub limit: f64,
    pub spent: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub id: String,
    pub scope_type: String,
    pub scope_id: String,
    pub amount: Option<String>,
    pub period: String,
    pub currency: String,
    pub pooled_limit_enabled: bool,
    pub pooled_monthly_credit_limit: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AuditRow {
    pub id: i64,
    pub at: String,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub before: Option<serde_json::Value>,
    pub after: Option<serde_json::Value>,
    pub reason: Option<String>,
}

pub struct Upsert {
    pub id: String,
    pub scope_type: String,
    pub scope_id: String,
    pub period: String,
    pub actor: String,
    pub amount: Option<Option<String>>,
    pub pooled_amount: Option<Option<String>>,
    pub pooled_paused: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    pub principal: String,
    pub period: String,
    pub amount: Option<String>,
    pub scope_type: Option<String>,
    pub scope_id: Option<String>,
    pub spend_limit_id: Option<String>,
    pub cents: f64,
    pub email: Option<String>,
    pub name: Option<String>,
    pub groups: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CostCursor {
    pub amount: String,
    pub principal: String,
    pub group: String,
    pub day: String,
}

#[derive(Clone, Debug)]
pub struct CostQuery {
    pub by_actor: bool,
    pub by_group: bool,
    pub daily: bool,
    pub start_day: String,
    pub end_day: String,
    pub actors: Option<Vec<String>>,
    pub groups: Option<Vec<String>>,
    pub time_sign: i64,
    pub amount_sign: i64,
    pub cursor: Option<CostCursor>,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CostRow {
    pub principal: String,
    pub group: String,
    pub day: String,
    pub amount: String,
    pub email: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug)]
pub enum CostRefusal {
    Busy,
    Timeout,
    Failed(StoreError),
}

pub trait Spend: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn caps<'a>(&'a self, sub: &'a str, groups: &'a [String], mode: &'a str, buckets: &'a [String; 3], pool_groups: &'a [String], month: &'a str) -> BoxFuture<'a, StoreResult<(Vec<Cap>, StoreResult<Vec<Pool>>)>>;
    fn totals<'a>(&'a self, sub: &'a str, buckets: &'a [String; 3]) -> BoxFuture<'a, StoreResult<[f64; 3]>>;
    fn real_spend(&self) -> BoxFuture<'_, StoreResult<bool>>;
    fn record_spend<'a>(&'a self, sub: &'a str, cents: f64, buckets: &'a [String; 3]) -> BoxFuture<'a, StoreResult<()>>;
    fn record_pooled<'a>(&'a self, month: &'a str, entries: &'a [(String, f64)]) -> BoxFuture<'a, StoreResult<()>>;
    fn record_identity<'a>(&'a self, sub: &'a str, email: Option<&'a str>, name: Option<&'a str>, groups: &'a [String]) -> BoxFuture<'a, StoreResult<()>>;
    fn record_groups<'a>(&'a self, sub: &'a str, groups: &'a [String], day: &'a str) -> BoxFuture<'a, StoreResult<()>>;
    fn limits<'a>(&'a self, scope_type: Option<&'a str>, cursor: Option<(&'a str, bool)>, limit: usize) -> BoxFuture<'a, StoreResult<Option<(Vec<Limit>, bool)>>>;
    fn limit<'a>(&'a self, id: &'a str) -> BoxFuture<'a, StoreResult<Option<Limit>>>;
    fn upsert_limit<'a>(&'a self, change: &'a Upsert) -> BoxFuture<'a, StoreResult<Result<(Option<Limit>, Limit), String>>>;
    fn delete_limit<'a>(&'a self, id: &'a str, actor: &'a str) -> BoxFuture<'a, StoreResult<Option<Limit>>>;
    fn pooled_spend<'a>(&'a self, groups: &'a [String], month: &'a str) -> BoxFuture<'a, StoreResult<Vec<(String, f64)>>>;
    fn audit_events<'a>(&'a self, before_id: Option<i64>, limit: usize) -> BoxFuture<'a, StoreResult<(Vec<AuditRow>, bool)>>;
    fn effective<'a>(&'a self, subs: &'a [String], periods: &'a [String], buckets: &'a [String], mode: &'a str) -> BoxFuture<'a, StoreResult<Vec<Effective>>>;
    fn spenders<'a>(&'a self, by_spend: Option<(&'a str, Option<f64>)>, after: Option<&'a str>, like: Option<&'a str>, limit: usize) -> BoxFuture<'a, StoreResult<Vec<(String, f64)>>>;
    fn cost<'a>(&'a self, query: &'a CostQuery) -> BoxFuture<'a, Result<Vec<CostRow>, CostRefusal>>;
}

const LIMIT_COLUMNS: &str = "id, scope_type, scope_id, amount, period, currency, pooled_limit_enabled, pooled_monthly_credit_limit, created_at, updated_at";

fn limit_rows(rows: &pg::Rows) -> Vec<Limit> {
    (0..rows.len())
        .map(|index| {
            let text = |column: &str| rows.get(index, column).map(str::to_string);
            Limit {
                id: text("id").unwrap_or_default(),
                scope_type: text("scope_type").unwrap_or_default(),
                scope_id: text("scope_id").unwrap_or_default(),
                amount: text("amount"),
                period: text("period").unwrap_or_default(),
                currency: text("currency").unwrap_or_default(),
                pooled_limit_enabled: text("pooled_limit_enabled").as_deref() == Some("t"),
                pooled_monthly_credit_limit: text("pooled_monthly_credit_limit"),
                created_at: iso(text("created_at").as_deref()),
                updated_at: iso(text("updated_at").as_deref()),
            }
        })
        .collect()
}

fn iso(text: Option<&str>) -> String {
    let Some(text) = text else { return String::new() };
    let normalized = if text.len() > 3 && (text.ends_with(|c: char| c.is_ascii_digit()) && text[text.len() - 3..].starts_with(['+', '-'])) { format!("{text}:00") } else { text.to_string() };
    chrono::DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z")
        .map(|at| at.with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|_| text.to_string())
}

fn texts(values: &[String]) -> Param {
    pg::text_array(values)
}

impl Postgres {
    async fn audit_insert(conn: &mut pg::Reserved, actor: &str, action: &str, target: &str, before: Option<&Limit>, after: Option<&Limit>) -> Result<(), PgError> {
        let json = |limit: Option<&Limit>| limit.map(|limit| super::admin::limit_json(limit).to_string());
        conn.query(
            "INSERT INTO admin_audit (actor, action, target, before, after, reason) VALUES ($1, $2, $3, $4::jsonb, $5::jsonb, $6)",
            &[Param::from(actor), Param::from(action), Param::from(target), Param::from(json(before)), Param::from(json(after)), Param::Null],
        )
        .await
        .map(|_| ())
    }

    async fn short(&self, sql: &str, params: Vec<Param>) -> StoreResult<pg::Rows> {
        let mut conn = self.pool.reserve().await?;
        conn.simple("BEGIN").await?;
        let outcome = async {
            conn.simple("SET LOCAL statement_timeout = '2s'").await?;
            conn.query(sql, &params).await
        }
        .await;
        match outcome {
            Ok(rows) => {
                conn.simple("COMMIT").await?;
                Ok(rows)
            }
            Err(error) => {
                let _ = conn.simple("ROLLBACK").await;
                Err(error.into())
            }
        }
    }
}

impl Spend for Postgres {
    fn caps<'a>(&'a self, sub: &'a str, groups: &'a [String], mode: &'a str, buckets: &'a [String; 3], pool_groups: &'a [String], month: &'a str) -> BoxFuture<'a, StoreResult<(Vec<Cap>, StoreResult<Vec<Pool>>)>> {
        async move {
            let mut conn = self.pool.reserve().await?;
            conn.simple("BEGIN").await?;
            conn.simple("SET LOCAL statement_timeout = '2s'").await?;
            let caps = conn
                .query(
                    "\n    WITH pb AS (\n      SELECT period, bucket, ordinality AS ord\n      FROM unnest($1::text[], $2::text[])\n        WITH ORDINALITY AS t(period, bucket)\n    )\n    SELECT pb.period, c.amount AS cap_cents, c.scope_type,\n           coalesce(s.cents, 0)::float8 AS spent_cents\n    FROM pb\n    JOIN caps_by_period($3, $4::text[], $5) c\n      ON c.period = pb.period\n    LEFT JOIN spend s ON s.principal = $6 AND s.period = pb.bucket\n    WHERE c.amount IS NOT NULL\n    ORDER BY pb.ord\n  ",
                    &[texts(&["daily".into(), "weekly".into(), "monthly".into()]), texts(buckets), Param::from(sub), texts(groups), Param::from(mode), Param::from(sub)],
                )
                .await;
            let pools = if pool_groups.is_empty() {
                Ok(Vec::new())
            } else {
                let _ = conn.simple("SET LOCAL statement_timeout = '300ms'").await;
                conn.query(
                    "\n    SELECT l.scope_id AS \"group\",\n           l.pooled_monthly_credit_limit::float8 AS \"limit\",\n           coalesce(s.cents, 0)::float8 AS spent\n    FROM spend_limits l\n    LEFT JOIN pooled_spend s\n      ON s.rbac_group_id = l.scope_id AND s.period = $1\n    WHERE l.scope_type = 'rbac_group' AND l.period = 'monthly'\n      AND l.scope_id = ANY($2::text[])\n      AND l.pooled_limit_enabled\n  ",
                    &[Param::from(month), texts(pool_groups)],
                )
                .await
                .map(|rows| {
                    (0..rows.len())
                        .map(|index| Pool {
                            group: rows.get(index, "group").unwrap_or("").to_string(),
                            limit: rows.get(index, "limit").and_then(|v| v.parse().ok()).unwrap_or(0.0),
                            spent: rows.get(index, "spent").and_then(|v| v.parse().ok()).unwrap_or(0.0),
                        })
                        .collect()
                })
                .map_err(StoreError::from)
            };
            let committed = conn.simple("COMMIT").await;
            let caps = caps?;
            committed?;
            let caps = (0..caps.len())
                .map(|index| Cap {
                    period: caps.get(index, "period").unwrap_or("").to_string(),
                    cap_cents: caps.get(index, "cap_cents").unwrap_or("0").to_string(),
                    scope_type: caps.get(index, "scope_type").unwrap_or("").to_string(),
                    spent_cents: caps.get(index, "spent_cents").and_then(|v| v.parse().ok()).unwrap_or(0.0),
                })
                .collect();
            Ok((caps, pools))
        }
        .boxed()
    }

    fn totals<'a>(&'a self, sub: &'a str, buckets: &'a [String; 3]) -> BoxFuture<'a, StoreResult<[f64; 3]>> {
        async move {
            let rows = self
                .short(
                    "\n      SELECT floor(coalesce(max(cents) FILTER (WHERE period = $1), 0))::float8 AS daily,\n             floor(coalesce(max(cents) FILTER (WHERE period = $2), 0))::float8 AS weekly,\n             floor(coalesce(max(cents) FILTER (WHERE period = $3), 0))::float8 AS monthly\n      FROM spend\n      WHERE principal = $4 AND period IN ($5, $6, $7)\n    ",
                    vec![Param::from(buckets[0].as_str()), Param::from(buckets[1].as_str()), Param::from(buckets[2].as_str()), Param::from(sub), Param::from(buckets[0].as_str()), Param::from(buckets[1].as_str()), Param::from(buckets[2].as_str())],
                )
                .await?;
            let read = |column: &str| rows.get(0, column).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            Ok([read("daily"), read("weekly"), read("monthly")])
        }
        .boxed()
    }

    fn real_spend(&self) -> BoxFuture<'_, StoreResult<bool>> {
        async move { Ok(self.run("SELECT 1 FROM spend WHERE cents > 0 LIMIT 1", vec![]).await?.len() > 0) }.boxed()
    }

    fn record_spend<'a>(&'a self, sub: &'a str, cents: f64, buckets: &'a [String; 3]) -> BoxFuture<'a, StoreResult<()>> {
        async move {
            let sql = "\n        INSERT INTO spend (principal, period, cents)\n        SELECT DISTINCT $1::text, b, $2::float8\n        FROM unnest($3::text[]) AS t(b)\n        ORDER BY 2\n        ON CONFLICT (principal, period) DO UPDATE\n          SET cents = spend.cents + EXCLUDED.cents, updated_at = now()\n      ";
            let params = || vec![Param::from(sub), Param::from(cents), texts(buckets)];
            match self.short(sql, params()).await {
                Err(error) if error.code.as_deref() == Some("57014") => self.short(sql, params()).await.map(|_| ()),
                other => other.map(|_| ()),
            }
        }
        .boxed()
    }

    fn record_pooled<'a>(&'a self, month: &'a str, entries: &'a [(String, f64)]) -> BoxFuture<'a, StoreResult<()>> {
        async move {
            let groups: Vec<String> = entries.iter().map(|(group, _)| group.clone()).collect();
            let cents: Vec<String> = entries.iter().map(|(_, cents)| super::js::number(*cents)).collect();
            self.run(
                "\n    INSERT INTO pooled_spend (rbac_group_id, period, cents)\n    SELECT rbac_group_id, $1, cents\n    FROM unnest(\n      $2::text[],\n      $3::float8[]\n    ) AS t(rbac_group_id, cents)\n    ORDER BY 1\n    ON CONFLICT (rbac_group_id, period) DO UPDATE\n      SET cents = pooled_spend.cents + EXCLUDED.cents, updated_at = now()\n  ",
                vec![Param::from(month), texts(&groups), Param::Text(format!("{{{}}}", cents.join(",")))],
            )
            .await
            .map(|_| ())
        }
        .boxed()
    }

    fn record_identity<'a>(&'a self, sub: &'a str, email: Option<&'a str>, name: Option<&'a str>, groups: &'a [String]) -> BoxFuture<'a, StoreResult<()>> {
        async move {
            let groups = serde_json::to_string(groups).unwrap_or_else(|_| "[]".into());
            self.short(
                "\n      INSERT INTO principal_emails (principal, email, name, groups) VALUES ($1, $2, $3, $4::jsonb)\n      ON CONFLICT (principal) DO UPDATE SET\n        email = coalesce($2, principal_emails.email),\n        name = coalesce($3, principal_emails.name),\n        groups = $4::jsonb,\n        updated_at = now()\n    ",
                vec![Param::from(sub), Param::from(email.map(str::to_string)), Param::from(name.map(str::to_string)), Param::from(groups)],
            )
            .await
            .map(|_| ())
        }
        .boxed()
    }

    fn record_groups<'a>(&'a self, sub: &'a str, groups: &'a [String], day: &'a str) -> BoxFuture<'a, StoreResult<()>> {
        async move {
            let mut unique: Vec<&String> = Vec::new();
            for group in groups {
                if !unique.contains(&group) {
                    unique.push(group);
                }
            }
            let groups = serde_json::to_string(&unique).unwrap_or_else(|_| "[]".into());
            self.short(
                "\n      INSERT INTO principal_groups (day, principal, groups) VALUES ($1, $2, $3::jsonb)\n      ON CONFLICT (day, principal) DO UPDATE SET groups = (\n        SELECT jsonb_agg(DISTINCT g)\n        FROM jsonb_array_elements(principal_groups.groups || EXCLUDED.groups) AS g\n      )\n      WHERE NOT principal_groups.groups @> EXCLUDED.groups\n    ",
                vec![Param::from(day), Param::from(sub), Param::from(groups)],
            )
            .await
            .map(|_| ())
        }
        .boxed()
    }

    fn limits<'a>(&'a self, scope_type: Option<&'a str>, cursor: Option<(&'a str, bool)>, limit: usize) -> BoxFuture<'a, StoreResult<Option<(Vec<Limit>, bool)>>> {
        async move {
            let mut at: Option<(String, String)> = None;
            if let Some((id, _)) = cursor {
                let rows = self.run("SELECT created_at::text AS created_at, id FROM spend_limits WHERE id = $1", vec![Param::from(id)]).await?;
                match rows.get(0, "created_at") {
                    Some(created) => at = Some((created.to_string(), id.to_string())),
                    None => return Ok(None),
                }
            }
            let kind = Param::from(scope_type.map(str::to_string));
            let rows = match (cursor, &at) {
                (Some((_, true)), Some((created, id))) => {
                    let rows = self
                        .run(
                            &format!("\n      SELECT {LIMIT_COLUMNS}\n      FROM spend_limits\n      WHERE (created_at, id) < ($1::timestamptz, $2)\n        AND ($3::text IS NULL OR scope_type = $4)\n      ORDER BY created_at DESC, id DESC LIMIT $5\n    "),
                            vec![Param::from(created.as_str()), Param::from(id.as_str()), kind.clone(), kind, Param::from((limit + 1) as i64)],
                        )
                        .await?;
                    let mut found = limit_rows(&rows);
                    let more = found.len() > limit;
                    found.truncate(limit);
                    found.reverse();
                    return Ok(Some((found, more)));
                }
                _ => {
                    let (created, id) = at.map_or((Param::Null, Param::Null), |(created, id)| (Param::from(created), Param::from(id)));
                    self.run(
                        &format!("\n      SELECT {LIMIT_COLUMNS}\n      FROM spend_limits\n      WHERE ($1::timestamptz IS NULL\n             OR (created_at, id) > ($2::timestamptz, $3))\n        AND ($4::text IS NULL OR scope_type = $5)\n      ORDER BY created_at, id LIMIT $6\n    "),
                        vec![created.clone(), created, id, kind.clone(), kind, Param::from((limit + 1) as i64)],
                    )
                    .await?
                }
            };
            let mut found = limit_rows(&rows);
            let more = found.len() > limit;
            found.truncate(limit);
            Ok(Some((found, more)))
        }
        .boxed()
    }

    fn limit<'a>(&'a self, id: &'a str) -> BoxFuture<'a, StoreResult<Option<Limit>>> {
        async move { Ok(limit_rows(&self.run(&format!("\n    SELECT {LIMIT_COLUMNS} FROM spend_limits WHERE id = $1\n  "), vec![Param::from(id)]).await?).into_iter().next()) }.boxed()
    }

    fn upsert_limit<'a>(&'a self, change: &'a Upsert) -> BoxFuture<'a, StoreResult<Result<(Option<Limit>, Limit), String>>> {
        async move {
            let mut conn = self.pool.reserve().await?;
            conn.simple("BEGIN").await?;
            let outcome = async {
                let lock = format!("spend_limits:{}:{}:{}", change.scope_type, change.scope_id, change.period);
                conn.query("SELECT pg_advisory_xact_lock(hashtext($1))", &[Param::from(lock)]).await?;
                let rows = conn
                    .query(
                        &format!("\n      SELECT {LIMIT_COLUMNS}\n      FROM spend_limits\n      WHERE scope_type = $1 AND scope_id = $2 AND period = $3\n      FOR UPDATE\n    "),
                        &[Param::from(change.scope_type.as_str()), Param::from(change.scope_id.as_str()), Param::from(change.period.as_str())],
                    )
                    .await?;
                let before = limit_rows(&rows).into_iter().next();
                let planned = match super::admin::plan_upsert(change, before.as_ref()) {
                    Ok(planned) => planned,
                    Err(message) => return Ok(Err(message)),
                };
                let rows = conn
                    .query(
                        &format!("\n      INSERT INTO spend_limits (id, scope_type, scope_id, period, created_by, amount, pooled_limit_enabled, pooled_monthly_credit_limit) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)\n      ON CONFLICT (scope_type, scope_id, period) DO UPDATE\n        SET amount = $6,\n            pooled_limit_enabled = $7,\n            pooled_monthly_credit_limit = $8,\n            updated_at = now()\n      RETURNING {LIMIT_COLUMNS}\n    "),
                        &[
                            Param::from(change.id.as_str()),
                            Param::from(change.scope_type.as_str()),
                            Param::from(change.scope_id.as_str()),
                            Param::from(change.period.as_str()),
                            Param::from(change.actor.as_str()),
                            Param::from(planned.0.clone()),
                            Param::from(planned.1),
                            Param::from(planned.2.clone()),
                        ],
                    )
                    .await?;
                let after = limit_rows(&rows).into_iter().next().ok_or_else(|| PgError { code: None, message: "spend limit upsert returned no row".into(), invalid_url: false })?;
                Self::audit_insert(&mut conn, &change.actor, "spend_limit.upsert", &after.id, before.as_ref(), Some(&after)).await?;
                Ok::<_, PgError>(Ok((before, after)))
            }
            .await;
            match outcome {
                Ok(Ok(done)) => {
                    conn.simple("COMMIT").await?;
                    Ok(Ok(done))
                }
                Ok(Err(message)) => {
                    conn.simple("ROLLBACK").await?;
                    Ok(Err(message))
                }
                Err(error) => {
                    let _ = conn.simple("ROLLBACK").await;
                    Err(error.into())
                }
            }
        }
        .boxed()
    }

    fn delete_limit<'a>(&'a self, id: &'a str, actor: &'a str) -> BoxFuture<'a, StoreResult<Option<Limit>>> {
        async move {
            let mut conn = self.pool.reserve().await?;
            conn.simple("BEGIN").await?;
            let outcome = async {
                let rows = conn.query(&format!("\n      DELETE FROM spend_limits WHERE id = $1 RETURNING {LIMIT_COLUMNS}\n    "), &[Param::from(id)]).await?;
                let Some(gone) = limit_rows(&rows).into_iter().next() else { return Ok(None) };
                Self::audit_insert(&mut conn, actor, "spend_limit.delete", id, Some(&gone), None).await?;
                Ok::<_, PgError>(Some(gone))
            }
            .await;
            match outcome {
                Ok(found) => {
                    conn.simple("COMMIT").await?;
                    Ok(found)
                }
                Err(error) => {
                    let _ = conn.simple("ROLLBACK").await;
                    Err(error.into())
                }
            }
        }
        .boxed()
    }

    fn pooled_spend<'a>(&'a self, groups: &'a [String], month: &'a str) -> BoxFuture<'a, StoreResult<Vec<(String, f64)>>> {
        async move {
            if groups.is_empty() {
                return Ok(Vec::new());
            }
            let rows = self.run("\n          SELECT rbac_group_id, cents FROM pooled_spend\n          WHERE period = $1\n            AND rbac_group_id = ANY($2::text[])\n        ", vec![Param::from(month), texts(groups)]).await?;
            Ok((0..rows.len()).map(|index| (rows.get(index, "rbac_group_id").unwrap_or("").to_string(), rows.get(index, "cents").and_then(|v| v.parse().ok()).unwrap_or(0.0))).collect())
        }
        .boxed()
    }

    fn audit_events<'a>(&'a self, before_id: Option<i64>, limit: usize) -> BoxFuture<'a, StoreResult<(Vec<AuditRow>, bool)>> {
        async move {
            let before = Param::from(before_id.map(|id| id.to_string()));
            let rows = self
                .run(
                    "\n    SELECT id, at, actor, action, target, before, after, reason\n    FROM admin_audit\n    WHERE ($1::bigint IS NULL OR id < $2::bigint)\n    ORDER BY id DESC LIMIT $3\n  ",
                    vec![before.clone(), before, Param::from((limit + 1) as i64)],
                )
                .await?;
            let mut found: Vec<AuditRow> = (0..rows.len())
                .map(|index| {
                    let text = |column: &str| rows.get(index, column).map(str::to_string);
                    AuditRow {
                        id: text("id").and_then(|id| id.parse().ok()).unwrap_or(0),
                        at: iso(text("at").as_deref()),
                        actor: text("actor").unwrap_or_default(),
                        action: text("action").unwrap_or_default(),
                        target: text("target").unwrap_or_default(),
                        before: text("before").and_then(|json| serde_json::from_str(&json).ok()),
                        after: text("after").and_then(|json| serde_json::from_str(&json).ok()),
                        reason: text("reason"),
                    }
                })
                .collect();
            let more = found.len() > limit;
            found.truncate(limit);
            Ok((found, more))
        }
        .boxed()
    }

    fn effective<'a>(&'a self, subs: &'a [String], periods: &'a [String], buckets: &'a [String], mode: &'a str) -> BoxFuture<'a, StoreResult<Vec<Effective>>> {
        async move {
            if subs.is_empty() {
                return Ok(Vec::new());
            }
            let rows = self
                .run(
                    "\n    WITH p AS (\n      SELECT principal, ordinality AS ord\n      FROM unnest($1::text[]) WITH ORDINALITY AS t(principal)\n    ),\n    per AS (\n    SELECT period, bucket, ordinality AS ord\n    FROM unnest($2::text[], $3::text[])\n      WITH ORDINALITY AS t(period, bucket)\n  )\n    SELECT p.principal, per.period, cap.amount, cap.scope_type,\n           cap.scope_id, cap.id AS spend_limit_id,\n           coalesce(s.cents, 0) AS cents,\n           e.email, e.name, e.groups\n    FROM p\n    CROSS JOIN per\n    LEFT JOIN principal_emails e ON e.principal = p.principal\n    LEFT JOIN LATERAL caps_by_period(\n      p.principal,\n      ARRAY(SELECT jsonb_array_elements_text(coalesce(e.groups, '[]'::jsonb))),\n      $4\n    ) cap ON cap.period = per.period\n    LEFT JOIN spend s ON s.principal = p.principal AND s.period = per.bucket\n    ORDER BY p.ord, per.ord\n  ",
                    vec![texts(subs), texts(periods), texts(buckets), Param::from(mode)],
                )
                .await?;
            Ok((0..rows.len())
                .map(|index| {
                    let text = |column: &str| rows.get(index, column).map(str::to_string);
                    Effective {
                        principal: text("principal").unwrap_or_default(),
                        period: text("period").unwrap_or_default(),
                        amount: text("amount"),
                        scope_type: text("scope_type"),
                        scope_id: text("scope_id"),
                        spend_limit_id: text("spend_limit_id"),
                        cents: text("cents").and_then(|cents| cents.parse().ok()).unwrap_or(0.0),
                        email: text("email"),
                        name: text("name"),
                        groups: text("groups").and_then(|json| serde_json::from_str(&json).ok()),
                    }
                })
                .collect())
        }
        .boxed()
    }

    fn spenders<'a>(&'a self, by_spend: Option<(&'a str, Option<f64>)>, after: Option<&'a str>, like: Option<&'a str>, limit: usize) -> BoxFuture<'a, StoreResult<Vec<(String, f64)>>> {
        async move {
            let like = Param::from(like.map(str::to_string));
            let after = Param::from(after.map(str::to_string));
            let rows = match by_spend {
                Some((bucket, cents)) => {
                    let cents = cents.map_or(Param::Null, Param::from);
                    self.run(
                        "\n    SELECT s.principal, s.cents FROM spend s\n    LEFT JOIN principal_emails e ON e.principal = s.principal\n    WHERE s.period = $1\n      AND ($2::float8 IS NULL\n           OR s.cents < $3\n           OR (s.cents = $4 AND s.principal > $5))\n      AND ($6::text IS NULL OR s.principal ILIKE $7\n           OR e.email ILIKE $8 OR e.name ILIKE $9)\n    ORDER BY s.cents DESC, s.principal LIMIT $10\n  ",
                        vec![Param::from(bucket), cents.clone(), cents.clone(), cents, after, like.clone(), like.clone(), like.clone(), like, Param::from(limit as i64)],
                    )
                    .await?
                }
                None => {
                    self.run(
                        "\n    SELECT s.principal FROM spend s\n    LEFT JOIN principal_emails e ON e.principal = s.principal\n    WHERE ($1::text IS NULL OR s.principal > $2)\n      AND ($3::text IS NULL OR s.principal ILIKE $4\n           OR e.email ILIKE $5 OR e.name ILIKE $6)\n    GROUP BY s.principal ORDER BY s.principal LIMIT $7\n  ",
                        vec![after.clone(), after, like.clone(), like.clone(), like.clone(), like, Param::from(limit as i64)],
                    )
                    .await?
                }
            };
            Ok((0..rows.len()).map(|index| (rows.get(index, "principal").unwrap_or("").to_string(), rows.get(index, "cents").and_then(|cents| cents.parse().ok()).unwrap_or(0.0))).collect())
        }
        .boxed()
    }

    fn cost<'a>(&'a self, query: &'a CostQuery) -> BoxFuture<'a, Result<Vec<CostRow>, CostRefusal>> {
        async move {
            let refusal = |error: PgError| if error.code.as_deref() == Some("57014") { CostRefusal::Timeout } else { CostRefusal::Failed(error.into()) };
            let mut conn = self.pool.reserve().await.map_err(refusal)?;
            conn.simple("BEGIN").await.map_err(refusal)?;
            let outcome = async {
                conn.simple("SET LOCAL statement_timeout = '10s'").await?;
                let lock = conn.query("SELECT pg_try_advisory_xact_lock($1) AS free", &[Param::from(COST_LOCK)]).await?;
                if lock.get(0, "free") != Some("t") {
                    return Ok(None);
                }
                let list = |values: &Option<Vec<String>>| values.as_ref().map_or(Param::Null, |values| texts(values));
                let cursor = query.cursor.as_ref();
                let rows = conn
                    .query(
                        "\n    WITH per AS (\n      SELECT CASE WHEN $1::boolean THEN s.principal ELSE '' END AS principal,\n             coalesce(member.rbac_group, '') AS rbac_group,\n             CASE WHEN $3::boolean THEN s.period ELSE $4::text END AS day,\n             round(sum(s.cents::numeric), 6) AS amount\n      FROM spend s\n      LEFT JOIN LATERAL (\n        SELECT g.groups FROM principal_groups g\n        WHERE ($2::boolean OR $5::text[] IS NOT NULL)\n          AND g.principal = s.principal\n          AND g.day IN (s.period, to_char(\n            CASE WHEN length(s.period) = 10 THEN s.period::date - 1 END,\n            'YYYY-MM-DD'))\n        ORDER BY g.day DESC LIMIT 1\n      ) held ON true\n      LEFT JOIN LATERAL jsonb_array_elements_text(held.groups) AS member(rbac_group)\n        ON $2::boolean\n        AND ($5::text[] IS NULL OR member.rbac_group = ANY($5::text[]))\n      WHERE s.period >= $4::text AND s.period < $7::text\n        AND length(s.period) = 10\n        AND ($6::text[] IS NULL OR s.principal = ANY($6::text[]))\n        AND ($5::text[] IS NULL OR held.groups ?| $5::text[])\n      GROUP BY 1, 2, 3\n    )\n    SELECT per.principal, per.rbac_group, per.day, per.amount::text AS amount,\n           e.email, e.name\n    FROM per\n    LEFT JOIN principal_emails e ON e.principal = per.principal\n    WHERE $8::numeric IS NULL\n       OR ($9::int * replace(per.day, '-', '')::int,\n           $10::int * per.amount, per.principal, per.rbac_group, per.day)\n        > ($9::int * replace($13::text, '-', '')::int,\n           $10::int * $8::numeric, $11::text,\n           $12::text, $13::text)\n    ORDER BY $9::int * replace(per.day, '-', '')::int,\n             $10::int * per.amount, per.principal, per.rbac_group, per.day\n    LIMIT $14\n  ",
                        &[
                            Param::from(query.by_actor),
                            Param::from(query.by_group),
                            Param::from(query.daily),
                            Param::from(query.start_day.as_str()),
                            list(&query.groups),
                            list(&query.actors),
                            Param::from(query.end_day.as_str()),
                            Param::from(cursor.map(|cursor| cursor.amount.clone())),
                            Param::from(query.time_sign),
                            Param::from(query.amount_sign),
                            Param::from(cursor.map(|cursor| cursor.principal.clone())),
                            Param::from(cursor.map(|cursor| cursor.group.clone())),
                            Param::from(cursor.map(|cursor| cursor.day.clone())),
                            Param::from((query.limit + 1) as i64),
                        ],
                    )
                    .await?;
                Ok::<_, PgError>(Some(
                    (0..rows.len())
                        .map(|index| {
                            let text = |column: &str| rows.get(index, column).map(str::to_string);
                            CostRow { principal: text("principal").unwrap_or_default(), group: text("rbac_group").unwrap_or_default(), day: text("day").unwrap_or_default(), amount: text("amount").unwrap_or_default(), email: text("email"), name: text("name") }
                        })
                        .collect(),
                ))
            }
            .await;
            match outcome {
                Ok(found) => {
                    conn.simple("COMMIT").await.map_err(refusal)?;
                    found.ok_or(CostRefusal::Busy)
                }
                Err(error) => {
                    let _ = conn.simple("ROLLBACK").await;
                    Err(refusal(error))
                }
            }
        }
        .boxed()
    }
}

const COST_LOCK: i64 = 6775157;

pub trait Backend: Store + Spend {}

impl<T: Store + Spend> Backend for T {}

#[derive(Default)]
pub struct Memory {
    rows: Mutex<HashMap<String, (String, Option<Instant>)>>,
    pub fail: AtomicBool,
    limits: Mutex<Vec<Limit>>,
    spend: Mutex<HashMap<(String, String), f64>>,
    pooled: Mutex<HashMap<(String, String), f64>>,
    audit: Mutex<Vec<AuditRow>>,
    principals: Mutex<HashMap<String, (Option<String>, Option<String>, Vec<String>)>>,
    held: Mutex<HashMap<(String, String), Vec<String>>>,
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn binding_limit<'a>(limits: &'a [Limit], sub: &str, groups: &[String], mode: &str, period: &str) -> Option<&'a Limit> {
    let mut candidates: Vec<&Limit> = limits
        .iter()
        .filter(|limit| limit.period == period)
        .filter(|limit| match limit.scope_type.as_str() {
            "user" => limit.scope_id == sub,
            "rbac_group" => groups.contains(&limit.scope_id),
            _ => true,
        })
        .collect();
    let rank = |limit: &Limit| match limit.scope_type.as_str() {
        "user" => 0,
        "rbac_group" => 1,
        _ => 2,
    };
    let amount = |limit: &Limit| limit.amount.as_deref().and_then(|amount| amount.parse::<i64>().ok());
    candidates.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then(((amount(a).is_none()) == (mode == "min")).cmp(&((amount(b).is_none()) == (mode == "min"))))
            .then_with(|| {
                if a.scope_type != "rbac_group" {
                    return std::cmp::Ordering::Equal;
                }
                let key = |limit: &Limit| amount(limit).map(|value| if mode == "min" { value } else { -value });
                match (key(a), key(b)) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                }
            })
            .then(a.id.cmp(&b.id))
    });
    candidates.first().copied()
}

impl Spend for Memory {
    fn caps<'a>(&'a self, sub: &'a str, groups: &'a [String], mode: &'a str, buckets: &'a [String; 3], pool_groups: &'a [String], month: &'a str) -> BoxFuture<'a, StoreResult<(Vec<Cap>, StoreResult<Vec<Pool>>)>> {
        let result = self.check().map(|()| {
            let limits = self.limits.lock().unwrap();
            let spend = self.spend.lock().unwrap();
            let mut caps = Vec::new();
            for (index, period) in ["daily", "weekly", "monthly"].into_iter().enumerate() {
                if let Some(chosen) = binding_limit(&limits, sub, groups, mode, period).filter(|limit| limit.amount.is_some()) {
                    caps.push(Cap {
                        period: period.into(),
                        cap_cents: chosen.amount.clone().unwrap_or_default(),
                        scope_type: chosen.scope_type.clone(),
                        spent_cents: spend.get(&(sub.to_string(), buckets[index].clone())).copied().unwrap_or(0.0),
                    });
                }
            }
            let pooled = self.pooled.lock().unwrap();
            let pools = limits
                .iter()
                .filter(|limit| limit.scope_type == "rbac_group" && limit.period == "monthly" && limit.pooled_limit_enabled && pool_groups.contains(&limit.scope_id))
                .map(|limit| Pool {
                    group: limit.scope_id.clone(),
                    limit: limit.pooled_monthly_credit_limit.as_deref().and_then(|value| value.parse().ok()).unwrap_or(0.0),
                    spent: pooled.get(&(limit.scope_id.clone(), month.to_string())).copied().unwrap_or(0.0),
                })
                .collect();
            (caps, Ok(pools))
        });
        async move { result }.boxed()
    }

    fn totals<'a>(&'a self, sub: &'a str, buckets: &'a [String; 3]) -> BoxFuture<'a, StoreResult<[f64; 3]>> {
        let result = self.check().map(|()| {
            let spend = self.spend.lock().unwrap();
            let read = |bucket: &String| spend.get(&(sub.to_string(), bucket.clone())).copied().unwrap_or(0.0).floor();
            [read(&buckets[0]), read(&buckets[1]), read(&buckets[2])]
        });
        async move { result }.boxed()
    }

    fn real_spend(&self) -> BoxFuture<'_, StoreResult<bool>> {
        let result = self.check().map(|()| self.spend.lock().unwrap().values().any(|cents| *cents > 0.0));
        async move { result }.boxed()
    }

    fn record_spend<'a>(&'a self, sub: &'a str, cents: f64, buckets: &'a [String; 3]) -> BoxFuture<'a, StoreResult<()>> {
        let result = self.check().map(|()| {
            let mut spend = self.spend.lock().unwrap();
            let mut seen = Vec::new();
            for bucket in buckets {
                if !seen.contains(&bucket) {
                    seen.push(bucket);
                    *spend.entry((sub.to_string(), bucket.clone())).or_insert(0.0) += cents;
                }
            }
        });
        async move { result }.boxed()
    }

    fn record_pooled<'a>(&'a self, month: &'a str, entries: &'a [(String, f64)]) -> BoxFuture<'a, StoreResult<()>> {
        let result = self.check().map(|()| {
            let mut pooled = self.pooled.lock().unwrap();
            for (group, cents) in entries {
                *pooled.entry((group.clone(), month.to_string())).or_insert(0.0) += cents;
            }
        });
        async move { result }.boxed()
    }

    fn record_identity<'a>(&'a self, sub: &'a str, email: Option<&'a str>, name: Option<&'a str>, groups: &'a [String]) -> BoxFuture<'a, StoreResult<()>> {
        let result = self.check().map(|()| {
            let mut principals = self.principals.lock().unwrap();
            let entry = principals.entry(sub.to_string()).or_insert((None, None, Vec::new()));
            if let Some(email) = email.filter(|email| !email.is_empty()) {
                entry.0 = Some(email.to_string());
            }
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                entry.1 = Some(name.to_string());
            }
            entry.2 = groups.to_vec();
        });
        async move { result }.boxed()
    }

    fn record_groups<'a>(&'a self, sub: &'a str, groups: &'a [String], day: &'a str) -> BoxFuture<'a, StoreResult<()>> {
        let result = self.check().map(|()| {
            let mut held = self.held.lock().unwrap();
            let entry = held.entry((day.to_string(), sub.to_string())).or_default();
            for group in groups {
                if !entry.contains(group) {
                    entry.push(group.clone());
                }
            }
        });
        async move { result }.boxed()
    }

    fn limits<'a>(&'a self, scope_type: Option<&'a str>, cursor: Option<(&'a str, bool)>, limit: usize) -> BoxFuture<'a, StoreResult<Option<(Vec<Limit>, bool)>>> {
        let result = self.check().map(|()| {
            let mut all: Vec<Limit> = self.limits.lock().unwrap().iter().filter(|row| scope_type.is_none_or(|kind| row.scope_type == kind)).cloned().collect();
            all.sort_by(|a, b| (a.created_at.as_str(), a.id.as_str()).cmp(&(b.created_at.as_str(), b.id.as_str())));
            let position = match cursor {
                Some((id, _)) => match self.limits.lock().unwrap().iter().find(|row| row.id == id) {
                    Some(row) => Some((row.created_at.clone(), row.id.clone())),
                    None => return None,
                },
                None => None,
            };
            let (page, more) = match (cursor, position) {
                (Some((_, true)), Some(at)) => {
                    let before: Vec<Limit> = all.into_iter().filter(|row| (row.created_at.clone(), row.id.clone()) < at).collect();
                    let more = before.len() > limit;
                    (before[before.len().saturating_sub(limit)..].to_vec(), more)
                }
                (_, at) => {
                    let after: Vec<Limit> = all.into_iter().filter(|row| at.as_ref().is_none_or(|at| (row.created_at.clone(), row.id.clone()) > *at)).collect();
                    let more = after.len() > limit;
                    (after.into_iter().take(limit).collect(), more)
                }
            };
            Some((page, more))
        });
        async move { result }.boxed()
    }

    fn limit<'a>(&'a self, id: &'a str) -> BoxFuture<'a, StoreResult<Option<Limit>>> {
        let result = self.check().map(|()| self.limits.lock().unwrap().iter().find(|row| row.id == id).cloned());
        async move { result }.boxed()
    }

    fn upsert_limit<'a>(&'a self, change: &'a Upsert) -> BoxFuture<'a, StoreResult<Result<(Option<Limit>, Limit), String>>> {
        let result = self.check().map(|()| {
            let mut limits = self.limits.lock().unwrap();
            let index = limits.iter().position(|row| row.scope_type == change.scope_type && row.scope_id == change.scope_id && row.period == change.period);
            let before = index.map(|index| limits[index].clone());
            let (amount, enabled, pooled) = super::admin::plan_upsert(change, before.as_ref())?;
            let now = now_iso();
            let after = match index {
                Some(index) => {
                    let row = &mut limits[index];
                    row.amount = amount;
                    row.pooled_limit_enabled = enabled;
                    row.pooled_monthly_credit_limit = pooled;
                    row.updated_at = now;
                    row.clone()
                }
                None => {
                    let row = Limit {
                        id: change.id.clone(),
                        scope_type: change.scope_type.clone(),
                        scope_id: change.scope_id.clone(),
                        amount,
                        period: change.period.clone(),
                        currency: "USD".into(),
                        pooled_limit_enabled: enabled,
                        pooled_monthly_credit_limit: pooled,
                        created_at: now.clone(),
                        updated_at: now,
                    };
                    limits.push(row.clone());
                    row
                }
            };
            let mut audit = self.audit.lock().unwrap();
            let id = audit.len() as i64 + 1;
            audit.push(AuditRow {
                id,
                at: now_iso(),
                actor: change.actor.clone(),
                action: "spend_limit.upsert".into(),
                target: after.id.clone(),
                before: before.as_ref().map(super::admin::limit_json),
                after: Some(super::admin::limit_json(&after)),
                reason: None,
            });
            Ok((before, after))
        });
        async move { result }.boxed()
    }

    fn delete_limit<'a>(&'a self, id: &'a str, actor: &'a str) -> BoxFuture<'a, StoreResult<Option<Limit>>> {
        let result = self.check().map(|()| {
            let mut limits = self.limits.lock().unwrap();
            let index = limits.iter().position(|row| row.id == id)?;
            let gone = limits.remove(index);
            let mut audit = self.audit.lock().unwrap();
            let next = audit.len() as i64 + 1;
            audit.push(AuditRow { id: next, at: now_iso(), actor: actor.into(), action: "spend_limit.delete".into(), target: id.into(), before: Some(super::admin::limit_json(&gone)), after: None, reason: None });
            Some(gone)
        });
        async move { result }.boxed()
    }

    fn pooled_spend<'a>(&'a self, groups: &'a [String], month: &'a str) -> BoxFuture<'a, StoreResult<Vec<(String, f64)>>> {
        let result = self.check().map(|()| {
            let pooled = self.pooled.lock().unwrap();
            groups.iter().filter_map(|group| pooled.get(&(group.clone(), month.to_string())).map(|cents| (group.clone(), *cents))).collect()
        });
        async move { result }.boxed()
    }

    fn audit_events<'a>(&'a self, before_id: Option<i64>, limit: usize) -> BoxFuture<'a, StoreResult<(Vec<AuditRow>, bool)>> {
        let result = self.check().map(|()| {
            let mut rows: Vec<AuditRow> = self.audit.lock().unwrap().iter().filter(|row| before_id.is_none_or(|before| row.id < before)).cloned().collect();
            rows.reverse();
            let more = rows.len() > limit;
            rows.truncate(limit);
            (rows, more)
        });
        async move { result }.boxed()
    }

    fn effective<'a>(&'a self, subs: &'a [String], periods: &'a [String], buckets: &'a [String], mode: &'a str) -> BoxFuture<'a, StoreResult<Vec<Effective>>> {
        let result = self.check().map(|()| {
            let limits = self.limits.lock().unwrap();
            let spend = self.spend.lock().unwrap();
            let principals = self.principals.lock().unwrap();
            let mut out = Vec::new();
            for sub in subs {
                let known = principals.get(sub);
                let groups = known.map(|known| known.2.clone()).unwrap_or_default();
                for (period, bucket) in periods.iter().zip(buckets) {
                    let cap = binding_limit(&limits, sub, &groups, mode, period);
                    out.push(Effective {
                        principal: sub.clone(),
                        period: period.clone(),
                        amount: cap.and_then(|cap| cap.amount.clone()),
                        scope_type: cap.map(|cap| cap.scope_type.clone()),
                        scope_id: cap.map(|cap| cap.scope_id.clone()),
                        spend_limit_id: cap.map(|cap| cap.id.clone()),
                        cents: spend.get(&(sub.clone(), bucket.clone())).copied().unwrap_or(0.0),
                        email: known.and_then(|known| known.0.clone()),
                        name: known.and_then(|known| known.1.clone()),
                        groups: known.map(|known| serde_json::json!(known.2)),
                    });
                }
            }
            out
        });
        async move { result }.boxed()
    }

    fn spenders<'a>(&'a self, by_spend: Option<(&'a str, Option<f64>)>, after: Option<&'a str>, like: Option<&'a str>, limit: usize) -> BoxFuture<'a, StoreResult<Vec<(String, f64)>>> {
        let result = self.check().map(|()| {
            let spend = self.spend.lock().unwrap();
            let principals = self.principals.lock().unwrap();
            let needle = like.map(|pattern| pattern.trim_matches('%').replace("\\%", "%").replace("\\_", "_").replace("\\\\", "\\").to_lowercase());
            let matches = |sub: &str| {
                let Some(needle) = &needle else { return true };
                let known = principals.get(sub);
                [Some(sub.to_string()), known.and_then(|known| known.0.clone()), known.and_then(|known| known.1.clone())].into_iter().flatten().any(|text| text.to_lowercase().contains(needle.as_str()))
            };
            match by_spend {
                Some((bucket, cents)) => {
                    let mut rows: Vec<(String, f64)> = spend.iter().filter(|((_, period), _)| period == bucket).map(|((sub, _), cents)| (sub.clone(), *cents)).filter(|(sub, _)| matches(sub)).collect();
                    rows.retain(|(sub, spent)| match cents {
                        None => true,
                        Some(last) => *spent < last || (*spent == last && after.is_some_and(|after| sub.as_str() > after)),
                    });
                    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                    rows.truncate(limit);
                    rows
                }
                None => {
                    let mut subs: Vec<String> = spend.keys().map(|(sub, _)| sub.clone()).filter(|sub| after.is_none_or(|after| sub.as_str() > after) && matches(sub)).collect();
                    subs.sort();
                    subs.dedup();
                    subs.truncate(limit);
                    subs.into_iter().map(|sub| (sub, 0.0)).collect()
                }
            }
        });
        async move { result }.boxed()
    }

    fn cost<'a>(&'a self, query: &'a CostQuery) -> BoxFuture<'a, Result<Vec<CostRow>, CostRefusal>> {
        let result = self.check().map_err(CostRefusal::Failed).map(|()| {
            let spend = self.spend.lock().unwrap();
            let held = self.held.lock().unwrap();
            let principals = self.principals.lock().unwrap();
            let mut sums: HashMap<(String, String, String), f64> = HashMap::new();
            for ((sub, period), cents) in spend.iter() {
                if period.len() != 10 || period.as_str() < query.start_day.as_str() || period.as_str() >= query.end_day.as_str() {
                    continue;
                }
                if query.actors.as_ref().is_some_and(|actors| !actors.contains(sub)) {
                    continue;
                }
                let before = chrono::NaiveDate::parse_from_str(period, "%Y-%m-%d").ok().and_then(|day| day.pred_opt()).map(|day| day.format("%Y-%m-%d").to_string());
                let groups = (query.by_group || query.groups.is_some()).then(|| held.get(&(period.clone(), sub.clone())).or_else(|| before.and_then(|day| held.get(&(day, sub.clone())))).cloned()).flatten();
                if let Some(wanted) = &query.groups {
                    if !groups.as_ref().is_some_and(|groups| groups.iter().any(|group| wanted.contains(group))) {
                        continue;
                    }
                }
                let members: Vec<String> = match (&groups, query.by_group) {
                    (Some(groups), true) => {
                        let kept: Vec<String> = groups.iter().filter(|group| query.groups.as_ref().is_none_or(|wanted| wanted.contains(group))).cloned().collect();
                        if kept.is_empty() { vec![String::new()] } else { kept }
                    }
                    _ => vec![String::new()],
                };
                for member in members {
                    let principal = if query.by_actor { sub.clone() } else { String::new() };
                    let day = if query.daily { period.clone() } else { query.start_day.clone() };
                    *sums.entry((principal, member, day)).or_insert(0.0) += cents;
                }
            }
            let key = |principal: &str, group: &str, day: &str, amount: f64| (query.time_sign * day.replace('-', "").parse::<i64>().unwrap_or(0), query.amount_sign as f64 * amount, principal.to_string(), group.to_string(), day.to_string());
            let after = query.cursor.as_ref().map(|cursor| key(&cursor.principal, &cursor.group, &cursor.day, cursor.amount.parse().unwrap_or(0.0)));
            let compare = |a: &(i64, f64, String, String, String), b: &(i64, f64, String, String, String)| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)).then(a.3.cmp(&b.3)).then(a.4.cmp(&b.4));
            let mut rows: Vec<((i64, f64, String, String, String), CostRow)> = sums
                .into_iter()
                .map(|((principal, group, day), cents)| {
                    let amount = (cents * 1e6).round() / 1e6;
                    let known = principals.get(&principal);
                    (key(&principal, &group, &day, amount), CostRow { principal: principal.clone(), group, day, amount: format!("{amount:.6}"), email: known.and_then(|known| known.0.clone()), name: known.and_then(|known| known.1.clone()) })
                })
                .filter(|(sort, _)| after.as_ref().is_none_or(|after| compare(sort, after) == std::cmp::Ordering::Greater))
                .collect();
            rows.sort_by(|a, b| compare(&a.0, &b.0));
            rows.truncate(query.limit + 1);
            rows.into_iter().map(|(_, row)| row).collect()
        });
        async move { result }.boxed()
    }
}

impl Memory {
    fn check(&self) -> StoreResult<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(StoreError { message: "Failed to connect".into(), code: Some("ERR_POSTGRES_CONNECTION_REFUSED".into()) });
        }
        Ok(())
    }

    fn live(entry: &(String, Option<Instant>)) -> bool {
        entry.1.is_none_or(|expires| expires > Instant::now())
    }
}

fn deadline(ttl_seconds: f64) -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs_f64(ttl_seconds.max(0.0)))
}

impl Store for Memory {
    fn set(&self, key: &str, value: &str, ttl_seconds: f64) -> BoxFuture<'_, StoreResult<()>> {
        let result = self.check().map(|()| {
            self.rows.lock().unwrap().insert(key.to_string(), (value.to_string(), deadline(ttl_seconds)));
        });
        async move { result }.boxed()
    }

    fn get(&self, key: &str) -> BoxFuture<'_, StoreResult<Option<String>>> {
        let result = self.check().map(|()| self.rows.lock().unwrap().get(key).filter(|entry| Self::live(entry)).map(|entry| entry.0.clone()));
        async move { result }.boxed()
    }

    fn set_if_unchanged(&self, key: &str, old: &str, new: &str, ttl_seconds: f64) -> BoxFuture<'_, StoreResult<bool>> {
        let result = self.check().map(|()| {
            let mut rows = self.rows.lock().unwrap();
            match rows.get_mut(key) {
                Some(entry) if entry.0 == old && Self::live(entry) => {
                    *entry = (new.to_string(), deadline(ttl_seconds));
                    true
                }
                _ => false,
            }
        });
        async move { result }.boxed()
    }

    fn del(&self, key: &str) -> BoxFuture<'_, StoreResult<()>> {
        let result = self.check().map(|()| {
            self.rows.lock().unwrap().remove(key);
        });
        async move { result }.boxed()
    }

    fn incr(&self, key: &str, window_seconds: f64) -> BoxFuture<'_, StoreResult<i64>> {
        let result = self.check().map(|()| {
            let mut rows = self.rows.lock().unwrap();
            let entry = rows.entry(key.to_string()).or_insert_with(|| ("0".into(), deadline(window_seconds)));
            if !Self::live(entry) {
                *entry = ("0".into(), deadline(window_seconds));
            }
            let next = entry.0.parse::<i64>().unwrap_or(0) + 1;
            entry.0 = next.to_string();
            next
        });
        async move { result }.boxed()
    }

    fn close(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_servers_are_named_below_the_floor() {
        assert_eq!(version_warning(100015.0).as_deref(), Some("Postgres 10 is below the supported floor (11) \u{2014} upgrade; PostgreSQL 10 is past upstream end-of-life"));
        assert_eq!(version_warning(110000.0), None);
        assert_eq!(version_warning(f64::NAN), None);
        assert_eq!(MIGRATIONS.len(), 8);
    }

    #[tokio::test]
    async fn memory_counters_and_compare_and_set_follow_the_kv_sql() {
        let store = Memory::default();
        assert_eq!(store.incr("rl:a", 60.0).await.unwrap(), 1);
        assert_eq!(store.incr("rl:a", 60.0).await.unwrap(), 2);
        store.set("k", "v1", 60.0).await.unwrap();
        assert!(!store.set_if_unchanged("k", "other", "v2", 60.0).await.unwrap());
        assert!(store.set_if_unchanged("k", "v1", "v2", 60.0).await.unwrap());
        assert_eq!(store.get("k").await.unwrap().as_deref(), Some("v2"));
        store.set("gone", "x", 0.0).await.unwrap();
        assert_eq!(store.get("gone").await.unwrap(), None);
        store.del("k").await.unwrap();
        assert_eq!(store.get("k").await.unwrap(), None);
    }
}
