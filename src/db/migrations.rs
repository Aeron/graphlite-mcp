use anyhow::{Result, anyhow};

// Each entry migrates version N to N+1 as a list of SQL statements.
// Never edit existing entries; only append.
const MIGRATIONS: &[&[&str]] = &[
    // v0 -> v1: initial schema
    &[
        // Tracking indexed source files for staleness detection
        "create table if not exists files (
            path       text    primary key,
            language   text    not null,
            mtime      integer not null,
            indexed_at integer not null,
            node_count integer not null default 0,
            edge_count integer not null default 0
        )",
        // Code symbol nodes: functions, types, modules, etc.
        "create table if not exists nodes (
            id         integer primary key autoincrement,
            kind       text    not null,
            name       text    not null,
            fqn        text    not null,
            file       text    not null,
            line       integer not null,
            col        integer not null default 0,
            language   text    not null,
            confidence text    not null default 'extracted',
            indexed_at integer not null
        )",
        // Unique FQN constraint: each symbol appears once per project
        "create unique index if not exists nodes_fqn_uq on nodes(fqn)",
        // Supporting find-by-name lookups (prefix search)
        "create index if not exists nodes_name_idx on nodes(name)",
        // Supporting file_symbols queries
        "create index if not exists nodes_file_idx on nodes(file)",
        // Directed edges between nodes or to unresolved external FQNs
        "create table if not exists edges (
            id         integer primary key autoincrement,
            from_id    integer not null references nodes(id) on delete cascade,
            to_fqn     text    not null,
            kind       text    not null,
            confidence text    not null default 'extracted',
            indexed_at integer not null
        )",
        // Supporting callers/callees and neighbor queries
        "create index if not exists edges_from_idx on edges(from_id)",
        // Supporting reverse lookups (who imports/calls this FQN?)
        "create index if not exists edges_to_idx on edges(to_fqn)",
    ],
];

/// Applies all pending migrations, each wrapped in an explicit transaction.
///
/// Wrapping each step atomically means a crash between statements leaves the
/// database at the previous version; on restart the same step is retried
/// cleanly from a known-good state rather than encountering half-applied DDL.
pub async fn run(conn: &libsql::Connection) -> Result<()> {
    let version = user_version(conn).await?;
    let total = MIGRATIONS.len();
    if version > total {
        tracing::warn!(
            db_version = version,
            code_version = total,
            "database schema is newer than this binary; some fields may be unrecognised"
        );
    }
    for (i, stmts) in MIGRATIONS.iter().enumerate().skip(version) {
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        let result: Result<()> = async {
            for stmt in *stmts {
                tx.execute(stmt, ()).await?;
            }
            tx.execute(&format!("pragma user_version = {}", i + 1), ())
                .await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => tx.commit().await?,
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(e);
            }
        };
    }
    Ok(())
}

async fn user_version(conn: &libsql::Connection) -> Result<usize> {
    let mut rows = conn.query("pragma user_version", ()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow!("pragma user_version returned no row"))?;
    let v: i64 = row.get(0)?;
    Ok(v as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libsql::Builder;

    async fn mem_conn() -> libsql::Connection {
        Builder::new_local(":memory:")
            .build()
            .await
            .unwrap()
            .connect()
            .unwrap()
    }

    #[tokio::test]
    async fn fresh_db_starts_at_version_zero() {
        let conn = mem_conn().await;
        assert_eq!(user_version(&conn).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn run_bumps_version_to_migration_count() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();
        assert_eq!(user_version(&conn).await.unwrap(), MIGRATIONS.len());
    }

    #[tokio::test]
    async fn run_is_idempotent() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();
        run(&conn).await.unwrap();
        assert_eq!(user_version(&conn).await.unwrap(), MIGRATIONS.len());
    }

    #[tokio::test]
    async fn run_creates_nodes_table() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();
        let mut rows = conn.query("select count(*) from nodes", ()).await.unwrap();
        assert!(rows.next().await.unwrap().is_some());
    }
}
