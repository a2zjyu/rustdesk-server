use crate::{ingest::Ingest, store::Store, unix_now, view};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions, SqliteConnection};
use std::{net::SocketAddr, sync::Arc};
use tower::ServiceExt;

const UUID: &[u8] = b"machine-uuid-1";
const LAN: &str = "192.168.0.7:5000";
const LTE: &str = "203.0.113.9:5000";

struct Fixture {
    _dir: tempfile::TempDir,
    // Kept open like a running hbbs, which holds its WAL database open.
    _hbbs: SqliteConnection,
    store: Arc<Store>,
    ingest: Router,
    view: Router,
}

async fn fixture(rate: u32) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let hbbs_path = dir.path().join("db_v2.sqlite3");
    let mut hbbs = SqliteConnectOptions::new()
        .filename(&hbbs_path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query(
        "create table peer (
            guid blob primary key not null,
            id varchar(100) not null,
            uuid blob not null,
            pk blob not null,
            created_at datetime not null default(current_timestamp),
            user blob,
            status tinyint,
            note varchar(300),
            info text not null
        ) without rowid",
    )
    .execute(&mut hbbs)
    .await
    .unwrap();
    for (guid, id, uuid, info) in [
        ("g1", "CAR-1", UUID, r#"{"ip":"::ffff:198.51.100.4"}"#),
        ("g2", "CAR-2", b"machine-uuid-2".as_slice(), r#"{"ip":"2001:db8::1"}"#),
    ] {
        sqlx::query("insert into peer (guid, id, uuid, pk, info) values (?, ?, ?, 'pk', ?)")
            .bind(guid.as_bytes())
            .bind(id)
            .bind(uuid)
            .bind(info)
            .execute(&mut hbbs)
            .await
            .unwrap();
    }
    let store = Arc::new(
        Store::open(&dir.path().join("db_devices.sqlite3"), &hbbs_path)
            .await
            .unwrap(),
    );
    let allow = view::parse_allow(view::DEFAULT_ALLOW).unwrap();
    Fixture {
        ingest: Ingest::new(store.clone(), rate).router(),
        view: view::View::new(store.clone(), allow, 60).router(),
        store,
        _hbbs: hbbs,
        _dir: dir,
    }
}

async fn send(app: &Router, method: &str, path: &str, from: &str, body: String) -> (StatusCode, String) {
    send_as(app, method, path, from, "application/json", body).await
}

async fn send_as(
    app: &Router,
    method: &str,
    path: &str,
    from: &str,
    content_type: &str,
    body: String,
) -> (StatusCode, String) {
    let from: SocketAddr = from.parse().unwrap();
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", content_type)
        .header("content-length", body.len())
        .extension(ConnectInfo(from))
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn heartbeat(id: &str, uuid: &[u8]) -> String {
    json!({"id": id, "uuid": base64::encode(uuid), "ver": 1005030, "modified_at": 0}).to_string()
}

fn sysinfo(id: &str, uuid: &[u8], hostname: &str) -> String {
    json!({
        "id": id, "uuid": base64::encode(uuid), "version": "1.5.3", "hostname": hostname,
        "os": "ubuntu / Linux 22.04", "cpu": "8/8 cores", "memory": "15.5GB", "username": "a2z",
    })
    .to_string()
}

async fn listed(view: &Router) -> Vec<Value> {
    let (status, body) = send(view, "GET", "/api/devices", LAN, String::new()).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_str::<Value>(&body).unwrap()["devices"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn lists_hbbs_peers_with_what_the_same_machine_reported() {
    let f = fixture(300).await;
    send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("CAR-1", UUID)).await;
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("CAR-1", UUID, "nx-01")).await;
    // Not in hbbs, and a registered ID claimed with another machine's UUID.
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("FAKE-9", UUID, "fake")).await;
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("CAR-1", b"other", "evil")).await;
    send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("CAR-2", b"other")).await;

    let devices = listed(&f.view).await;
    assert_eq!(devices.len(), 2);
    let car1 = &devices[0];
    assert_eq!(car1["id"], "CAR-1");
    assert_eq!(car1["hostname"], "nx-01");
    assert_eq!(car1["version"], "1.5.3");
    assert_eq!(car1["ip"], "198.51.100.4");
    assert_eq!(car1["heartbeat_ip"], "203.0.113.9");
    assert_eq!(car1["online"], true);
    assert!(car1["created_at"].as_str().unwrap().ends_with('Z'));
    let car2 = &devices[1];
    assert_eq!(car2["id"], "CAR-2");
    assert_eq!(car2["online"], false);
    assert_eq!(car2["heartbeat_at"], Value::Null);

    let later = f.store.list(unix_now() + 61, 60).await.unwrap();
    assert!(!later[0].online);
    assert!(later[0].heartbeat_at.is_some());
}

#[tokio::test]
async fn replies_carry_nothing_the_client_would_act_on() {
    let f = fixture(300).await;
    for (id, uuid) in [("CAR-1", UUID), ("FAKE-9", b"x".as_slice())] {
        let (status, body) = send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat(id, uuid)).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "{}"));
        let (status, body) = send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo(id, uuid, "h")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "OK"));
    }
}

#[tokio::test]
async fn ingest_port_serves_only_the_two_bounded_posts() {
    let f = fixture(3).await;
    let other = "192.168.0.8:5000";
    let get = |path: &'static str| send(&f.ingest, "GET", path, other, String::new());
    assert_eq!(get("/").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get("/api/devices").await.0, StatusCode::NOT_FOUND);
    let big = format!("{{\"id\":\"{}\"}}", "a".repeat(9000));
    assert_eq!(
        send(&f.ingest, "POST", "/api/sysinfo", "192.168.0.9:5000", big).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // Three per window from one source; another source is unaffected.
    for expected in [StatusCode::OK, StatusCode::OK, StatusCode::OK, StatusCode::TOO_MANY_REQUESTS] {
        assert_eq!(
            send(&f.ingest, "POST", "/api/heartbeat", LAN, heartbeat("CAR-1", UUID)).await.0,
            expected
        );
    }
    assert_eq!(
        send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("CAR-1", UUID)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn device_list_is_refused_outside_the_allowed_networks() {
    let f = fixture(300).await;
    for path in ["/", "/api/devices"] {
        assert_eq!(send(&f.view, "GET", path, LAN, String::new()).await.0, StatusCode::OK);
        assert_eq!(
            send(&f.view, "GET", path, "[::ffff:10.1.2.3]:5000", String::new()).await.0,
            StatusCode::OK
        );
        assert_eq!(
            send(&f.view, "GET", path, LTE, String::new()).await.0,
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn marks_a_device_as_vehicle_or_pc() {
    let f = fixture(300).await;
    let mark = |from: &'static str, body: Value| {
        send(&f.view, "POST", "/api/devices/kind", from, body.to_string())
    };
    // CAR-2 never reported; it can still be marked.
    assert_eq!(mark(LAN, json!({"id": "CAR-2", "kind": "vehicle"})).await.0, StatusCode::NO_CONTENT);
    assert_eq!(mark(LAN, json!({"id": "CAR-1", "kind": "pc"})).await.0, StatusCode::NO_CONTENT);
    let devices = listed(&f.view).await;
    assert_eq!(devices[0]["kind"], "pc");
    assert_eq!(devices[1]["kind"], "vehicle");

    assert_eq!(mark(LAN, json!({"id": "CAR-1", "kind": null})).await.0, StatusCode::NO_CONTENT);
    assert_eq!(listed(&f.view).await[0]["kind"], Value::Null);

    assert_eq!(mark(LAN, json!({"id": "FAKE-9", "kind": "pc"})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        mark(LAN, json!({"id": "CAR-2", "kind": "truck"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(mark(LTE, json!({"id": "CAR-2", "kind": "pc"})).await.0, StatusCode::FORBIDDEN);
    // What a form on another site could send.
    let form = send_as(
        &f.view,
        "POST",
        "/api/devices/kind",
        LAN,
        "text/plain",
        json!({"id": "CAR-2", "kind": "pc"}).to_string(),
    );
    assert_eq!(form.await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(listed(&f.view).await[1]["kind"], "vehicle");
}
