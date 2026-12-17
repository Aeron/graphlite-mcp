use anyhow::{Result, anyhow, bail};
use libsql::Connection;

/// SQL batches for initializing the graph schema
const MIGRATIONS: &[&[&str]] = &[&[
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
        language text    not null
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
    "create table meta (
        key   text primary key,
        value text not null
    )",
    "create table call_sites (
        caller_id  integer not null references nodes(id) on delete cascade,
        raw_callee text    not null
    )",
    "create index call_sites_caller_idx on call_sites(caller_id)",
]];

const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Initializes an empty database or validates the existing schema.
pub async fn run(conn: &Connection) -> Result<()> {
    // Validating current databases on one snapshot without reserving the writer
    let tx = conn.transaction().await?;
    let initialized = is_initialized(&tx).await?;
    tx.commit().await?;
    if initialized {
        return Ok(());
    }

    let tx = conn
        .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
        .await?;
    if !is_initialized(&tx).await? {
        if tx
            .query("select 1 from sqlite_schema limit 1", ())
            .await?
            .next()
            .await?
            .is_some()
        {
            bail!("unversioned database is not empty; use a fresh --db-dir and reindex");
        }
        for &migration in MIGRATIONS {
            for &statement in migration {
                tx.execute(statement, ()).await?;
            }
        }
        tx.execute(&format!("pragma user_version = {SCHEMA_VERSION}"), ())
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Checks the schema version and layout on the caller's snapshot.
pub(super) async fn is_initialized(conn: &Connection) -> Result<bool> {
    if check_version(conn).await? == 0 {
        return Ok(false);
    }
    check_schema(conn).await?;
    Ok(true)
}

/// Checks the graph layout without writing to an existing database.
async fn check_schema(conn: &Connection) -> Result<()> {
    for (table, expected) in [
        ("files", "path,language,mtime"),
        ("nodes", "id,kind,name,fqn,file,line,col,language"),
        ("edges", "id,from_id,to_fqn,kind"),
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
    Ok(())
}

/// Rejects unsupported schema versions without changing database settings or data.
async fn check_version(conn: &Connection) -> Result<usize> {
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
    async fn run_sets_current_version() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();
        assert_eq!(check_version(&conn).await.unwrap(), SCHEMA_VERSION as usize);
    }

    #[tokio::test]
    async fn run_is_idempotent() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();
        conn.execute(
            "insert into files (path, language, mtime) values ('src/lib.rs', 'rust', 123)",
            (),
        )
        .await
        .unwrap();

        run(&conn).await.unwrap();

        assert_eq!(check_version(&conn).await.unwrap(), SCHEMA_VERSION as usize);
        let mut rows = conn.query("select mtime from files", ()).await.unwrap();
        assert_eq!(
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
            123
        );
    }

    #[tokio::test]
    async fn run_creates_call_sites() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();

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
        run(&conn).await.unwrap();

        for (table, expected) in [
            ("files", &["path", "language", "mtime"][..]),
            (
                "nodes",
                &[
                    "id", "kind", "name", "fqn", "file", "line", "col", "language",
                ][..],
            ),
            ("edges", &["id", "from_id", "to_fqn", "kind"][..]),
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
    async fn run_creates_only_graph_tables() {
        let conn = mem_conn().await;
        run(&conn).await.unwrap();
        let mut rows = conn
            .query(
                "select name from sqlite_schema where type = 'table' and name not glob 'sqlite_*' order by name",
                (),
            )
            .await
            .unwrap();
        let mut tables = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            tables.push(row.get::<String>(0).unwrap());
        }
        assert_eq!(tables, ["call_sites", "edges", "files", "meta", "nodes"]);
    }
}
