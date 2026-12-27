use clap::Parser;
use dotenvy::dotenv;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tonic::transport::Server;
use vector_xlite::customizer::SqliteConnectionCustomizer;
use vector_xlite_grpc::{
    proto::vector_x_lite_pb_server::VectorXLitePbServer, vector_xlite_grpc::VectorXLiteGrpc,
};

const DEFAULT_SQLITE_PATH: &str = "./data/vectorxlite.db";
const DEFAULT_INDEX_PATH: &str = "./data/indexes";

#[derive(Parser, Debug)]
#[command(name = "vector_xlite_grpc")]
#[command(about = "VectorXLite gRPC Server", long_about = None)]
struct Args {
    /// Port to listen on (overrides GRPC_ADDR env variable)
    #[arg(short, long)]
    port: Option<u16>,

    /// SQLite database file (overrides SQLITE_PATH env variable)
    #[arg(long)]
    sqlite_path: Option<PathBuf>,

    /// Directory for HNSW index files, one per collection
    /// (overrides INDEX_PATH env variable)
    #[arg(long)]
    index_path: Option<PathBuf>,
}

/// Priority: command-line arg > env variable > default.
fn resolve_path(arg: Option<PathBuf>, env_name: &str, default: &str) -> PathBuf {
    arg.or_else(|| {
        env::var(env_name)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    })
    .unwrap_or_else(|| PathBuf::from(default))
}

/// Creates the database's parent directory and returns an absolute path to the
/// database file.
fn prepare_sqlite_path(path: &Path) -> std::io::Result<PathBuf> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&parent)?;
    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("SQLITE_PATH '{}' has no file name", path.display()),
        )
    })?;
    Ok(std::fs::canonicalize(parent)?.join(file_name))
}

/// Creates the index directory and returns its absolute path.
///
/// The path is written unquoted into `CREATE VIRTUAL TABLE ... USING vectorlite(...)`,
/// so characters that would break that argument list are rejected.
fn prepare_index_dir(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    let dir = std::fs::canonicalize(path)?;
    let s = dir.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "INDEX_PATH must be valid UTF-8",
        )
    })?;
    if s.chars()
        .any(|c| c.is_whitespace() || matches!(c, ',' | '(' | ')' | '\'' | '"' | ';'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "INDEX_PATH '{}' must not contain whitespace or any of , ( ) ' \" ;",
                s
            ),
        ));
    }
    Ok(dir)
}

/// Resolves when the process receives Ctrl-C (SIGINT) or, on Unix, SIGTERM
/// (what `docker stop` sends).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            eprintln!("failed to listen for Ctrl-C: {}", e);
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                eprintln!("failed to listen for SIGTERM: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    println!("VectorXLite gRPC server shutting down");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenv().ok();

    let args = Args::parse();

    let sqlite_path = prepare_sqlite_path(&resolve_path(
        args.sqlite_path.clone(),
        "SQLITE_PATH",
        DEFAULT_SQLITE_PATH,
    ))?;
    let index_dir = prepare_index_dir(&resolve_path(
        args.index_path.clone(),
        "INDEX_PATH",
        DEFAULT_INDEX_PATH,
    ))?;

    println!("SQLite database: {}", sqlite_path.display());
    println!("HNSW index directory: {}", index_dir.display());

    let manager = SqliteConnectionManager::file(&sqlite_path);

    let pool = Pool::builder()
        .max_size(15)
        .connection_customizer(SqliteConnectionCustomizer::new())
        .build(manager)?;

    // Priority: command-line arg > env variable > default
    let addr = if let Some(port) = args.port {
        format!("0.0.0.0:{}", port)
    } else {
        env::var("GRPC_ADDR").unwrap_or(String::from("0.0.0.0:50051"))
    };

    let addr = addr.parse()?;

    println!("VectorXLite gRPC server starting on {}", addr);

    // The pool moves into the service: once the service is dropped, the last
    // pool handle goes away and its connections close.
    let vxlite = Arc::new(VectorXLiteGrpc::new(pool, index_dir));

    Server::builder()
        .add_service(VectorXLitePbServer::from_arc(vxlite.clone()))
        .serve_with_shutdown(addr, shutdown_signal())
        .await?;

    // vectorlite writes an HNSW index to its file only when the SQLite
    // connection that holds it closes. That connection belongs to `vxlite`,
    // so it must be dropped (not just abandoned at process exit) for the
    // indexes to be saved. Wait briefly for in-flight requests to release
    // their handles first.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut vxlite = vxlite;
    loop {
        match Arc::try_unwrap(vxlite) {
            Ok(inner) => {
                drop(inner);
                println!("Database closed and HNSW indexes saved");
                break;
            }
            Err(still_shared) => {
                if Instant::now() >= deadline {
                    eprintln!(
                        "warning: requests still running after shutdown; \
                         HNSW indexes may not be saved"
                    );
                    break;
                }
                vxlite = still_shared;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    Ok(())
}
