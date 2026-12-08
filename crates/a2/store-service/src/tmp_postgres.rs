//! A Postgres server for tests.

use std::{
    env,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use sqlx::PgPool;
use tokio::time::sleep;

/// A Postgres server of its own in a temporary directory, removed on drop.
pub(crate) struct TmpPostgres {
    port: u16,
    data_dir: PathBuf,
    server: Child,
}

impl TmpPostgres {
    pub(crate) async fn init() -> Self {
        let port = test_utils::reserve_tcp_port().expect("a free port");
        let data_dir = env::temp_dir().join(format!("store-service-postgres-{port}"));
        let _ = std::fs::remove_dir_all(&data_dir);
        let initdb = Command::new("initdb")
            .arg("-D")
            .arg(&data_dir)
            .args(["-U", "postgres", "--auth=trust"])
            .output()
            .expect("initdb runs; is Postgres installed?");
        assert!(
            initdb.status.success(),
            "initdb: {}",
            String::from_utf8_lossy(&initdb.stderr)
        );
        let server = Command::new("postgres")
            .arg("-D")
            .arg(&data_dir)
            .args(["-p", &port.to_string(), "-h", "127.0.0.1", "-k"])
            .arg(&data_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("postgres starts");
        let db = Self {
            port,
            data_dir,
            server,
        };
        for _ in 0..300 {
            if PgPool::connect(&db.url()).await.is_ok() {
                return db;
            }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("postgres did not start");
    }

    pub(crate) fn url(&self) -> String {
        format!("postgres://postgres@127.0.0.1:{}/postgres", self.port)
    }

    /// A pool of the server's default database.
    pub(crate) async fn pool(&self) -> PgPool {
        PgPool::connect(&self.url()).await.unwrap()
    }

    /// A pool of a new database `store_{n}` of the server.
    pub(crate) async fn fresh_pool(&self, n: u32) -> PgPool {
        sqlx::query(&format!("CREATE DATABASE store_{n}"))
            .execute(&self.pool().await)
            .await
            .unwrap();
        let url = format!("postgres://postgres@127.0.0.1:{}/store_{n}", self.port);
        PgPool::connect(&url).await.unwrap()
    }
}

impl Drop for TmpPostgres {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}
