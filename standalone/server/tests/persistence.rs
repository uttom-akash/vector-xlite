//! Data must survive a server restart (issue #19).
//!
//! Each test starts the real server binary with its own SQLITE_PATH and
//! INDEX_PATH, stops it with SIGTERM (what `docker stop` sends) and starts it
//! again on the same files.
#![cfg(unix)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use tonic::transport::Channel;
use vector_xlite_grpc::proto::vector_x_lite_pb_client::VectorXLitePbClient;
use vector_xlite_grpc::proto::{
    CollectionConfigPb, CollectionExistsRequestPb, DeleteCollectionRequestPb, InsertPointPb,
    SearchPointPb, SearchResponsePb,
};

struct TestDirs {
    root: PathBuf,
}

impl TestDirs {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "vxlite_persistence_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        TestDirs { root }
    }

    fn sqlite_path(&self) -> PathBuf {
        self.root.join("db").join("vectorxlite.db")
    }

    fn index_dir(&self) -> PathBuf {
        self.root.join("indexes")
    }
}

impl Drop for TestDirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct ServerProcess {
    child: Option<Child>,
    port: u16,
}

impl ServerProcess {
    async fn start(dirs: &TestDirs) -> (Self, VectorXLitePbClient<Channel>) {
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_vector_xlite_grpc"))
            .arg("--port")
            .arg(port.to_string())
            .env("SQLITE_PATH", dirs.sqlite_path())
            .env("INDEX_PATH", dirs.index_dir())
            .env_remove("GRPC_ADDR")
            .spawn()
            .expect("failed to start server");
        let mut server = ServerProcess {
            child: Some(child),
            port,
        };
        let client = server.connect().await;
        (server, client)
    }

    async fn connect(&mut self) -> VectorXLitePbClient<Channel> {
        let addr = format!("http://127.0.0.1:{}", self.port);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("server exited before accepting connections: {status}");
            }
            match VectorXLitePbClient::connect(addr.clone()).await {
                Ok(client) => return client,
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => panic!("server did not start on {addr}: {e}"),
            }
        }
    }

    /// Sends SIGTERM and waits for a clean exit.
    fn stop(mut self) {
        let mut child = self.child.take().unwrap();
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status()
            .expect("failed to run kill");
        assert!(status.success(), "kill -TERM failed");

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "server exited with {status}");
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("server did not stop within 30s of SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn create_collection(client: &mut VectorXLitePbClient<Channel>, name: &str) {
    client
        .create_collection(CollectionConfigPb {
            collection_name: name.to_string(),
            distance: "cosine".to_string(),
            vector_dimension: 3,
            payload_table_schema: format!(
                "create table {name} (rowid integer primary key, label text)"
            ),
            index_file_path: String::new(),
        })
        .await
        .expect("create_collection failed");
}

async fn insert(client: &mut VectorXLitePbClient<Channel>, name: &str, id: i64, v: [f32; 3]) {
    client
        .insert(InsertPointPb {
            collection_name: name.to_string(),
            id,
            vector: v.to_vec(),
            payload_insert_query: format!("insert into {name} (label) values ('label_{id}')"),
        })
        .await
        .expect("insert failed");
}

async fn search(
    client: &mut VectorXLitePbClient<Channel>,
    name: &str,
    v: [f32; 3],
    top_k: u32,
) -> SearchResponsePb {
    client
        .search(SearchPointPb {
            collection_name: name.to_string(),
            vector: v.to_vec(),
            top_k,
            payload_search_query: format!("select rowid, label from {name}"),
        })
        .await
        .expect("search failed")
        .into_inner()
}

fn label_of(resp: &SearchResponsePb, index: usize) -> String {
    resp.results[index]
        .payload
        .iter()
        .find(|kv| kv.key == "label")
        .map(|kv| kv.value.clone())
        .unwrap_or_default()
}

fn index_file(dirs: &TestDirs, name: &str) -> PathBuf {
    dirs.index_dir().join(format!("{name}.idx"))
}

fn assert_non_empty_file(path: &Path) {
    let meta = std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("index file {} missing: {e}", path.display()));
    assert!(meta.len() > 0, "index file {} is empty", path.display());
}

#[tokio::test(flavor = "multi_thread")]
async fn data_survives_restart() {
    let dirs = TestDirs::new("restart");

    let (server, mut client) = ServerProcess::start(&dirs).await;
    create_collection(&mut client, "items").await;
    insert(&mut client, "items", 1, [1.0, 0.0, 0.0]).await;
    insert(&mut client, "items", 2, [0.0, 1.0, 0.0]).await;
    insert(&mut client, "items", 3, [0.0, 0.0, 1.0]).await;

    let before = search(&mut client, "items", [0.1, 0.9, 0.0], 1).await;
    assert_eq!(before.results.len(), 1);
    assert_eq!(before.results[0].rowid, 2);
    drop(client);
    server.stop();

    assert!(dirs.sqlite_path().exists(), "database file missing");
    assert_non_empty_file(&index_file(&dirs, "items"));

    let (server, mut client) = ServerProcess::start(&dirs).await;
    let exists = client
        .collection_exists(CollectionExistsRequestPb {
            collection_name: "items".to_string(),
        })
        .await
        .unwrap()
        .into_inner()
        .exists;
    assert!(exists, "collection lost after restart");

    let after = search(&mut client, "items", [0.1, 0.9, 0.0], 1).await;
    assert_eq!(after.results.len(), 1, "vectors lost after restart");
    assert_eq!(after.results[0].rowid, 2);
    assert_eq!(label_of(&after, 0), "label_2");

    let all = search(&mut client, "items", [0.0, 0.0, 1.0], 10).await;
    let mut ids: Vec<i64> = all.results.iter().map(|r| r.rowid).collect();
    ids.sort();
    assert_eq!(ids, vec![1, 2, 3]);

    // Inserts after a restart are saved too.
    insert(&mut client, "items", 4, [1.0, 1.0, 0.0]).await;
    drop(client);
    server.stop();

    let (server, mut client) = ServerProcess::start(&dirs).await;
    let resp = search(&mut client, "items", [1.0, 1.0, 0.0], 1).await;
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].rowid, 4);
    drop(client);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn collections_never_share_an_index_file() {
    let dirs = TestDirs::new("separate");

    let (server, mut client) = ServerProcess::start(&dirs).await;
    create_collection(&mut client, "alpha").await;
    create_collection(&mut client, "beta").await;
    insert(&mut client, "alpha", 1, [1.0, 0.0, 0.0]).await;
    insert(&mut client, "beta", 7, [0.0, 1.0, 0.0]).await;

    // A client may not point a collection at another collection's file.
    let alpha_file = std::fs::canonicalize(dirs.index_dir())
        .unwrap()
        .join("alpha.idx");
    let err = client
        .create_collection(CollectionConfigPb {
            collection_name: "gamma".to_string(),
            distance: "cosine".to_string(),
            vector_dimension: 3,
            payload_table_schema: String::new(),
            index_file_path: alpha_file.to_str().unwrap().to_string(),
        })
        .await
        .expect_err("collection with another collection's index file was accepted");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);

    // Names that differ only by case map to the same table and file.
    let err = client
        .create_collection(CollectionConfigPb {
            collection_name: "ALPHA".to_string(),
            distance: "cosine".to_string(),
            vector_dimension: 3,
            payload_table_schema: String::new(),
            index_file_path: String::new(),
        })
        .await
        .expect_err("case-variant collection name was accepted");
    assert_eq!(err.code(), tonic::Code::AlreadyExists);

    drop(client);
    server.stop();

    assert_non_empty_file(&index_file(&dirs, "alpha"));
    assert_non_empty_file(&index_file(&dirs, "beta"));

    let (server, mut client) = ServerProcess::start(&dirs).await;
    let alpha = search(&mut client, "alpha", [0.0, 1.0, 0.0], 10).await;
    let beta = search(&mut client, "beta", [1.0, 0.0, 0.0], 10).await;
    assert_eq!(
        alpha.results.iter().map(|r| r.rowid).collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        beta.results.iter().map(|r| r.rowid).collect::<Vec<_>>(),
        vec![7]
    );
    drop(client);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn deleted_collection_does_not_come_back() {
    let dirs = TestDirs::new("delete");

    let (server, mut client) = ServerProcess::start(&dirs).await;
    create_collection(&mut client, "items").await;
    insert(&mut client, "items", 1, [1.0, 0.0, 0.0]).await;
    drop(client);
    server.stop();
    assert_non_empty_file(&index_file(&dirs, "items"));

    let (server, mut client) = ServerProcess::start(&dirs).await;
    client
        .delete_collection(DeleteCollectionRequestPb {
            collection_name: "items".to_string(),
        })
        .await
        .expect("delete_collection failed");
    assert!(
        !index_file(&dirs, "items").exists(),
        "index file kept after delete_collection"
    );

    create_collection(&mut client, "items").await;
    let resp = search(&mut client, "items", [1.0, 0.0, 0.0], 10).await;
    assert!(
        resp.results.is_empty(),
        "recreated collection returned old vectors: {:?}",
        resp.results.iter().map(|r| r.rowid).collect::<Vec<_>>()
    );
    drop(client);
    server.stop();
}
