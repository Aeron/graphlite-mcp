use anyhow::{Result, anyhow, bail};
use libsql::Connection;

const SCHEMA_VERSION: i64 = 1;

/// SQL statements for the compressed graph schema
const SCHEMA: &[&str] = &[
    "create table files (
        path     text    primary key,
        language text    not null,
        mtime    integer not null
    )",
    "create table nodes (
        id       integer primary key autoincrement,
        kind     text    not null,
        name     text    not null,
        fqn      text    not null,
        file     text    not null,
        line     integer not null,
        col      integer not null default 0,
        language text    not null,
        content  text    not null default ''
    )",
    "create unique index nodes_fqn_uq on nodes(fqn)",
    "create index nodes_name_idx on nodes(name)",
    "create index nodes_file_idx on nodes(file)",
    "create table edges (
        id      integer primary key autoincrement,
        from_id integer not null references nodes(id) on delete cascade,
        to_fqn  text    not null,
        kind    text    not null
    )",
    "create index edges_from_idx on edges(from_id)",
    "create index edges_to_idx on edges(to_fqn)",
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
    "create table call_sites (
        caller_id  integer not null references nodes(id) on delete cascade,
        raw_callee text    not null
    )",
    "create index call_sites_caller_idx on call_sites(caller_id)",
];

/// Initializes an empty database or validates the existing schema and model.
pub async fn run(
    conn: &libsql::Connection,
    model_name: &str,
    embedding_dimensions: usize,
) -> Result<()> {
    let tx = conn
        .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
        .await?;
    let version = check_version(&tx).await?;
    if version == 0 {
        if tx
            .query("select 1 from sqlite_schema limit 1", ())
            .await?
            .next()
            .await?
            .is_some()
        {
            bail!("unversioned database is not empty; use a fresh --db-dir and reindex");
        }
        if embedding_dimensions == 0 {
            bail!("embedding dimensions must be greater than zero");
        }
        let embedding_dimensions = embedding_dimensions.to_string();
        for statement in SCHEMA {
            tx.execute(
                &statement.replace("{embedding_dimensions}", &embedding_dimensions),
                (),
            )
            .await?;
        }
        tx.execute(&format!("pragma user_version = {SCHEMA_VERSION}"), ())
            .await?;
        tx.execute(
            "insert into meta (key, value) values ('embedding_model', ?)",
            libsql::params![model_name],
        )
        .await?;
    } else {
        check_schema_and_model(&tx, model_name).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Checks the compressed layout and model without writing to an existing database.
pub(super) async fn check_schema_and_model(conn: &Connection, model_name: &str) -> Result<()> {
    // Distinguishing compressed v1 from the old development schema with the same version
    for (table, expected) in [
        ("files", "path,language,mtime"),
        ("nodes", "id,kind,name,fqn,file,line,col,language,content"),
        ("edges", "id,from_id,to_fqn,kind"),
        ("node_embeddings", "node_id,embedding"),
        ("meta", "key,value"),
        ("call_sites", "caller_id,raw_callee"),
    ] {
        let mut rows = conn
            .query(
                "select group_concat(name) from (select name from pragma_table_info(?) order by cid)
                 where exists (select 1 from sqlite_schema where type = 'table' and name = ?)",
                libsql::params![table, table],
            )
            .await?;
        let columns: Option<String> = rows
            .next()
            .await?
            .expect("aggregate returns one row")
            .get(0)?;
        if columns.as_deref() != Some(expected) {
            bail!("incompatible graph database layout ({table}); use a fresh --db-dir and reindex");
        }
    }
    let mut rows = conn
        .query("select value from meta where key = 'embedding_model'", ())
        .await?;
    let stored: String = rows
        .next()
        .await?
        .ok_or_else(|| {
            anyhow!("embedding model metadata is missing; use a fresh --db-dir and reindex")
        })?
        .get(0)?;
    if stored != model_name {
        return Err(anyhow!(
            "embedding model mismatch: DB was created with '{}' but '{}' was requested; use the original model or use a fresh --db-dir and reindex",
            stored,
            model_name,
        ));
    }
    Ok(())
}

/// Rejects unsupported schema versions without changing database settings or data.
pub(super) async fn check_version(conn: &Connection) -> Result<usize> {
    let mut rows = conn.query("pragma user_version", ()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow!("pragma user_version returned no row"))?;
    let version: i64 = row.get(0)?;
    if version != 0 && version != SCHEMA_VERSION {
        bail!(
            "unsupported graph database schema version {version} (supported: {SCHEMA_VERSION}); use a compatible GraphLite version or a fresh --db-dir and reindex"
        );
    }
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
        assert_eq!(check_version(&conn).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn run_bumps_version_to_one() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();
        assert_eq!(check_version(&conn).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn run_is_idempotent() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();
        conn.execute(
            "insert into files (path, language, mtime) values ('src/lib.rs', 'rust', 123)",
            (),
        )
        .await
        .unwrap();

        run(&conn, "test-model", 2).await.unwrap();

        assert_eq!(check_version(&conn).await.unwrap(), 1);
        let mut rows = conn.query("select mtime from files", ()).await.unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            123
        );
    }

    #[tokio::test]
    async fn run_creates_call_sites() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();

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
    async fn run_creates_current_schema() {
        let conn = mem_conn().await;
        run(&conn, "test-model", 2).await.unwrap();

        for (table, expected) in [
            ("files", &["path", "language", "mtime"][..]),
            (
                "nodes",
                &[
                    "id", "kind", "name", "fqn", "file", "line", "col", "language", "content",
                ][..],
            ),
            ("edges", &["id", "from_id", "to_fqn", "kind"][..]),
            ("node_embeddings", &["node_id", "embedding"][..]),
            ("meta", &["key", "value"][..]),
            ("call_sites", &["caller_id", "raw_callee"][..]),
        ] {
            let mut rows = conn
                .query(&format!("pragma table_info({table})"), ())
                .await
                .unwrap();
            let mut columns = Vec::new();
            while let Some(row) = rows.next().await.unwrap() {
                columns.push(row.get::<String>(1).unwrap());
            }
            assert_eq!(columns, expected, "unexpected columns in {table}");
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
