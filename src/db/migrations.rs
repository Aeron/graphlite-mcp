use anyhow::{Result, anyhow};

// Each entry migrates version N to N+1 as a list of SQL statements
// Existing entries stay immutable; new migrations append to the list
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
    // v1 -> v2: semantic code chunks and vector retrieval
    &[
        "alter table nodes add column content text not null default ''",
        "create table node_embeddings (
            node_id   integer primary key references nodes(id) on delete cascade,
            embedding f32_blob({embedding_dimensions}) not null
        )",
        "create index node_embeddings_embedding_idx on node_embeddings (
            libsql_vector_idx(embedding, 'metric=cosine')
        )",
        "create table meta (
            key   text primary key,
            value text not null
        )",
        "update files set mtime = -1",
    ],
    // v2 -> v3: comment-enriched semantic chunks
    &["update files set mtime = -1"],
    // v3 -> v4: remove derivable and unused index metadata
    &[
        "alter table files drop column indexed_at",
        "alter table files drop column node_count",
        "alter table files drop column edge_count",
        "alter table nodes drop column confidence",
        "alter table nodes drop column indexed_at",
        "alter table edges drop column confidence",
        "alter table edges drop column indexed_at",
    ],
    // v4 to v5: persisted call sites
    &[
        "create table call_sites (
            caller_id  integer not null references nodes(id) on delete cascade,
            raw_callee text    not null
        )",
        "create index call_sites_caller_idx on call_sites(caller_id)",
        "update files set mtime = -1",
    ],
    // v5 to v6: nanosecond mtimes and corrected Rust inline-module method FQNs
    &["update files set mtime = -1"],
    // v6 to v7: corrected Rust public and multiline import targets
    &["update files set mtime = -1 where language = 'rust'"],
];

/// Applies pending migrations and model metadata in one immediate transaction.
pub async fn run(
    conn: &libsql::Connection,
    model_name: &str,
    embedding_dimensions: usize,
) -> Result<()> {
    let tx = conn
        .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
        .await?;
    let version = transaction_user_version(&tx).await?;
    let total = MIGRATIONS.len();
    if version < total && embedding_dimensions == 0 {
        return Err(anyhow!("embedding dimensions must be greater than zero"));
    }
    if version > total {
        tracing::warn!(
            db_version = version,
            code_version = total,
            "database schema is newer than this binary; some fields may be unrecognised"
        );
    } else {
        let embedding_dimensions = embedding_dimensions.to_string();
        for (index, statements) in MIGRATIONS.iter().enumerate().skip(version) {
            for statement in *statements {
                tx.execute(
                    &statement.replace("{embedding_dimensions}", &embedding_dimensions),
                    (),
                )
                .await?;
            }
            tx.execute(&format!("pragma user_version = {}", index + 1), ())
                .await?;
        }
    }
    check_embedding_model(&tx, model_name).await?;
    tx.commit().await?;
    Ok(())
}

async fn check_embedding_model(tx: &libsql::Transaction, model_name: &str) -> Result<()> {
    tx.execute(
        "insert or ignore into meta (key, value) values ('embedding_model', ?)",
        libsql::params![model_name],
    )
    .await?;
    let mut rows = tx
        .query("select value from meta where key = 'embedding_model'", ())
        .await?;
    let stored: String = rows
        .next()
        .await?
        .ok_or_else(|| anyhow!("embedding model metadata was not recorded"))?
        .get(0)?;
    if stored != model_name {
        return Err(anyhow!(
            "embedding model mismatch: DB was created with '{}' but '{}' was requested; use the original model or delete the database to start fresh",
            stored,
            model_name,
        ));
    }
    Ok(())
}

#[cfg(test)]
async fn user_version(conn: &libsql::Connection) -> Result<usize> {
    let mut rows = conn.query("pragma user_version", ()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow!("pragma user_version returned no row"))?;
    let version: i64 = row.get(0)?;
    Ok(version as usize)
}

async fn transaction_user_version(tx: &libsql::Transaction) -> Result<usize> {
    let mut rows = tx.query("pragma user_version", ()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow!("pragma user_version returned no row"))?;
    let version: i64 = row.get(0)?;
    Ok(version as usize)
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
        run(&conn, "test-model", 2).await.unwrap();
        assert_eq!(user_version(&conn).await.unwrap(), MIGRATIONS.len());
    }

    #[tokio::test]
    async fn run_is_idempotent() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();
        run(&conn, "test-model", 2).await.unwrap();
        assert_eq!(user_version(&conn).await.unwrap(), MIGRATIONS.len());
    }

    #[tokio::test]
    async fn comment_context_migration_invalidates_indexed_mtimes() {
        let conn = mem_conn().await;
        for statements in &MIGRATIONS[..2] {
            for statement in *statements {
                conn.execute(&statement.replace("{embedding_dimensions}", "2"), ())
                    .await
                    .unwrap();
            }
        }
        conn.execute("pragma user_version = 2", ()).await.unwrap();
        conn.execute(
            "insert into files (path, language, mtime, indexed_at) \
             values ('src/lib.rs', 'rust', 123, 123)",
            (),
        )
        .await
        .unwrap();

        run(&conn, "test-model", 2).await.unwrap();

        let mut rows = conn
            .query("select mtime from files where path = 'src/lib.rs'", ())
            .await
            .unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            -1
        );
    }

    #[tokio::test]
    async fn call_site_migration_creates_schema_and_invalidates_mtimes() {
        let conn = mem_conn().await;
        for statements in &MIGRATIONS[..4] {
            for statement in *statements {
                conn.execute(&statement.replace("{embedding_dimensions}", "2"), ())
                    .await
                    .unwrap();
            }
        }
        conn.execute("pragma user_version = 4", ()).await.unwrap();
        conn.execute(
            "insert into files (path, language, mtime) values ('src/lib.rs', 'rust', 123)",
            (),
        )
        .await
        .unwrap();

        run(&conn, "test-model", 2).await.unwrap();

        let mut rows = conn
            .query("select mtime from files where path = 'src/lib.rs'", ())
            .await
            .unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            -1
        );

        let mut rows = conn
            .query("pragma foreign_key_list(call_sites)", ())
            .await
            .unwrap();
        let foreign_key = rows.next().await.unwrap().unwrap();
        assert_eq!(foreign_key.get::<String>(2).unwrap(), "nodes");
        assert_eq!(foreign_key.get::<String>(3).unwrap(), "caller_id");
        assert_eq!(foreign_key.get::<String>(6).unwrap(), "CASCADE");

        let mut rows = conn
            .query(
                "select count(*) from sqlite_master
                 where type = 'index' and name = 'call_sites_caller_idx'",
                (),
            )
            .await
            .unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn nanosecond_mtime_migration_invalidates_indexed_files() {
        let conn = mem_conn().await;
        for statements in &MIGRATIONS[..5] {
            for statement in *statements {
                conn.execute(&statement.replace("{embedding_dimensions}", "2"), ())
                    .await
                    .unwrap();
            }
        }
        conn.execute("pragma user_version = 5", ()).await.unwrap();
        conn.execute(
            "insert into files (path, language, mtime) values ('src/lib.rs', 'rust', 123)",
            (),
        )
        .await
        .unwrap();
        run(&conn, "test-model", 2).await.unwrap();
        let mut rows = conn
            .query("select mtime from files where path = 'src/lib.rs'", ())
            .await
            .unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            -1
        );
    }

    #[tokio::test]
    async fn rust_import_migration_invalidates_only_rust_files_once() {
        let conn = mem_conn().await;
        for statements in &MIGRATIONS[..6] {
            for statement in *statements {
                conn.execute(&statement.replace("{embedding_dimensions}", "2"), ())
                    .await
                    .unwrap();
            }
        }
        conn.execute("pragma user_version = 6", ()).await.unwrap();
        conn.execute("insert into files (path, language, mtime) values ('lib.rs', 'rust', 123), ('lib.go', 'go', 123), ('lib.py', 'python', 123)", ()).await.unwrap();
        run(&conn, "test-model", 2).await.unwrap();
        let mut rows = conn
            .query("select language, mtime from files order by language", ())
            .await
            .unwrap();
        for (language, mtime) in [("go", 123), ("python", 123), ("rust", -1)] {
            let row = rows.next().await.unwrap().unwrap();
            assert_eq!(row.get::<String>(0).unwrap(), language);
            assert_eq!(row.get::<i64>(1).unwrap(), mtime);
        }
        drop(rows);

        // Retaining fresh index state when the migration has already run
        conn.execute("update files set mtime = 456 where language = 'rust'", ())
            .await
            .unwrap();
        run(&conn, "test-model", 2).await.unwrap();
        let mut rows = conn
            .query("select mtime from files where language = 'rust'", ())
            .await
            .unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            456
        );
    }

    #[tokio::test]
    async fn metadata_cleanup_migration_removes_legacy_columns() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();

        for (table, removed) in [
            ("files", &["indexed_at", "node_count", "edge_count"][..]),
            ("nodes", &["confidence", "indexed_at"][..]),
            ("edges", &["confidence", "indexed_at"][..]),
        ] {
            let mut rows = conn
                .query(&format!("pragma table_info({table})"), ())
                .await
                .unwrap();
            let mut columns = Vec::new();
            while let Some(row) = rows.next().await.unwrap() {
                columns.push(row.get::<String>(1).unwrap());
            }
            assert!(
                removed
                    .iter()
                    .all(|column| !columns.iter().any(|name| name == column))
            );
        }
    }

    #[tokio::test]
    async fn run_creates_nodes_and_vector_index() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();
        let mut rows = conn
            .query("pragma table_info(node_embeddings)", ())
            .await
            .unwrap();
        let mut embedding_type = None;
        while let Some(row) = rows.next().await.unwrap() {
            if row.get::<String>(1).unwrap() == "embedding" {
                embedding_type = Some(row.get::<String>(2).unwrap());
            }
        }
        assert_eq!(embedding_type.as_deref(), Some("f32_blob(2)"));

        let mut rows = conn
            .query(
                "select count(*) from sqlite_master
                 where type = 'index' and name = 'node_embeddings_embedding_idx'",
                (),
            )
            .await
            .unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            1
        );
    }
}
