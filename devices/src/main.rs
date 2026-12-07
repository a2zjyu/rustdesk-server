mod ingest;
mod store;
#[cfg(test)]
mod tests;
mod view;

use clap::{App, Arg};
use std::{
    error::Error,
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("hbbs-devices: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let args = App::new("hbbs-devices")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Collects the heartbeat/sysinfo that RustDesk clients post to port 21114 and lists the hbbs devices registered as vehicles")
        .arg(Arg::with_name("ingest").long("ingest").takes_value(true).default_value("0.0.0.0:21114")
            .help("Address clients post heartbeat/sysinfo to (must be reachable by the devices)"))
        .arg(Arg::with_name("view").long("view").takes_value(true).default_value("127.0.0.1:21120")
            .help("Address of the device list page (internal network only)"))
        .arg(Arg::with_name("view-allow").long("view-allow").takes_value(true).default_value(view::DEFAULT_ALLOW)
            .help("Comma separated networks allowed to open the device list page"))
        .arg(Arg::with_name("hbbs-db").long("hbbs-db").takes_value(true).default_value("./db_v2.sqlite3")
            .help("hbbs database, opened read-only"))
        .arg(Arg::with_name("db").long("db").takes_value(true).default_value("./db_devices.sqlite3")
            .help("Database this service writes what devices report to"))
        .arg(Arg::with_name("online-secs").long("online-secs").takes_value(true).default_value("60")
            .help("A device is online if its last heartbeat is at most this old (clients send one every 15s)"))
        .arg(Arg::with_name("rate").long("rate").takes_value(true).default_value("300")
            .help("Requests accepted per source address (IPv6: per /64) in 10 seconds"))
        .get_matches();
    let arg = |name: &str| args.value_of(name).unwrap_or_default();
    let ingest_addr: SocketAddr = arg("ingest").parse().map_err(|e| format!("--ingest: {e}"))?;
    let view_addr: SocketAddr = arg("view").parse().map_err(|e| format!("--view: {e}"))?;
    let allow = view::parse_allow(arg("view-allow")).map_err(|e| format!("--view-allow: {e}"))?;
    let online_secs: i64 = arg("online-secs").parse().map_err(|e| format!("--online-secs: {e}"))?;
    let rate: u32 = arg("rate").parse().map_err(|e| format!("--rate: {e}"))?;

    let _logger = flexi_logger::Logger::try_with_env_or_str("info")?.start()?;

    let store = Arc::new(store::Store::open(Path::new(arg("db")), Path::new(arg("hbbs-db"))).await?);
    let ingest = ingest::Ingest::new(store.clone(), rate);
    let view = view::View::new(store, allow, online_secs);

    let window = ingest.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(ingest::RATE_WINDOW);
        loop {
            tick.tick().await;
            window.reset_window();
        }
    });

    // No keep-alive on the public side: with the header timeout below, a
    // connection cannot stay open without sending a request.
    let ingest_server = hyper::Server::try_bind(&ingest_addr)
        .map_err(|e| format!("bind {ingest_addr}: {e}"))?
        .http1_keepalive(false)
        .http1_header_read_timeout(HEADER_READ_TIMEOUT)
        .serve(ingest.router().into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown());
    let view_server = hyper::Server::try_bind(&view_addr)
        .map_err(|e| format!("bind {view_addr}: {e}"))?
        .http1_header_read_timeout(HEADER_READ_TIMEOUT)
        .serve(view.router().into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown());
    log::info!("ingest on {ingest_addr}, device list on http://{view_addr}/");
    tokio::try_join!(ingest_server, view_server)?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = interrupt() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    interrupt().await
}

async fn interrupt() {
    if tokio::signal::ctrl_c().await.is_err() {
        // Without a signal handler there is nothing to wait for; keep serving.
        std::future::pending::<()>().await
    }
}
