use crate::{ingest::Ingest, store::Store, unix_now, view};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions, Connection, SqliteConnection};
use std::{net::SocketAddr, sync::Arc};
use tower::ServiceExt;

const UUID: &[u8] = b"machine-uuid-1";
const LAN: &str = "192.168.0.7:5000";
const LTE: &str = "203.0.113.9:5000";

struct Fixture {
    _dir: tempfile::TempDir,
    // Kept open like a running hbbs, which holds its WAL database open.
    hbbs: SqliteConnection,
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
        hbbs,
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

async fn vehicle(view: &Router, method: &str, from: &str, id: &str) -> StatusCode {
    send(view, method, "/api/vehicles", from, json!({"id": id}).to_string()).await.0
}

#[tokio::test]
async fn lists_vehicles_with_what_the_same_machine_reported() {
    let f = fixture(300).await;
    for id in ["CAR-1", "CAR-2"] {
        assert_eq!(vehicle(&f.view, "POST", LAN, id).await, StatusCode::NO_CONTENT);
    }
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
async fn devices_not_registered_as_vehicles_are_neither_listed_nor_kept() {
    let f = fixture(300).await;
    // CAR-2 stands for someone's PC: hbbs knows it, nobody registered it here.
    assert_eq!(vehicle(&f.view, "POST", LAN, "CAR-1").await, StatusCode::NO_CONTENT);
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("CAR-1", UUID, "nx-01")).await;
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("CAR-2", b"machine-uuid-2", "kim-pc")).await;
    send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("CAR-2", b"machine-uuid-2")).await;

    let (_, body) = send(&f.view, "GET", "/api/devices", LAN, String::new()).await;
    assert!(!body.contains("CAR-2") && !body.contains("kim-pc"));
    let devices = listed(&f.view).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["hostname"], "nx-01");

    // Registering it later shows nothing from before.
    assert_eq!(vehicle(&f.view, "POST", LAN, "CAR-2").await, StatusCode::NO_CONTENT);
    let devices = listed(&f.view).await;
    assert_eq!(devices[1]["id"], "CAR-2");
    assert_eq!(devices[1]["hostname"], Value::Null);
    assert_eq!(devices[1]["heartbeat_at"], Value::Null);

}

#[tokio::test]
async fn a_vehicle_keeps_its_reports_across_an_id_change_and_loses_them_when_removed() {
    let mut f = fixture(300).await;
    assert_eq!(vehicle(&f.view, "POST", LAN, "CAR-1").await, StatusCode::NO_CONTENT);
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("CAR-1", UUID, "nx-01")).await;
    // What hbbs does on Change ID: same guid, new ID.
    sqlx::query("update peer set id = 'GJ-1' where id = 'CAR-1'")
        .execute(&mut f.hbbs)
        .await
        .unwrap();
    let devices = listed(&f.view).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], "GJ-1");
    assert_eq!(devices[0]["hostname"], "nx-01");

    // The old ID is no vehicle any more; say so instead of claiming a removal.
    let (status, body) =
        send(&f.view, "DELETE", "/api/vehicles", LAN, json!({"id": "CAR-1"}).to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("unknown_id"));
    assert_eq!(listed(&f.view).await.len(), 1);

    assert_eq!(vehicle(&f.view, "DELETE", LAN, "GJ-1").await, StatusCode::NO_CONTENT);
    assert!(listed(&f.view).await.is_empty());
    // A report already on its way when the vehicle was removed is not kept.
    send(&f.ingest, "POST", "/api/sysinfo", LTE, sysinfo("GJ-1", UUID, "nx-01")).await;
    send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("GJ-1", UUID)).await;
    assert_eq!(vehicle(&f.view, "POST", LAN, "GJ-1").await, StatusCode::NO_CONTENT);
    let devices = listed(&f.view).await;
    assert_eq!(devices[0]["hostname"], Value::Null);
    assert_eq!(devices[0]["heartbeat_at"], Value::Null);
}

#[tokio::test]
async fn a_device_whose_install_script_marked_it_registers_itself_as_a_vehicle() {
    let f = fixture(300).await;
    let marked = |id: &str, uuid: &[u8], host: &str| {
        let mut report: Value = serde_json::from_str(&sysinfo(id, uuid, host)).unwrap();
        report["preset-note"] = json!("vehicle");
        report.to_string()
    };
    // Heartbeats alone say nothing about what the device is.
    send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("CAR-1", UUID)).await;
    assert!(listed(&f.view).await.is_empty());
    // The mark counts only from the machine hbbs knows under that ID.
    send(&f.ingest, "POST", "/api/sysinfo", LTE, marked("CAR-2", b"other", "evil")).await;
    send(&f.ingest, "POST", "/api/sysinfo", LTE, marked("FAKE-9", UUID, "fake")).await;
    assert!(listed(&f.view).await.is_empty());

    send(&f.ingest, "POST", "/api/sysinfo", LTE, marked("CAR-1", UUID, "nx-01")).await;
    send(&f.ingest, "POST", "/api/heartbeat", LTE, heartbeat("CAR-1", UUID)).await;
    let devices = listed(&f.view).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], "CAR-1");
    assert_eq!(devices[0]["hostname"], "nx-01");
    assert_eq!(devices[0]["online"], true);
}

#[tokio::test]
async fn vehicles_are_registered_by_id_from_the_allowed_networks_only() {
    let f = fixture(300).await;
    let (status, body) =
        send(&f.view, "POST", "/api/vehicles", LAN, json!({"id": "FAKE-9"}).to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("unknown_id"));
    assert_eq!(vehicle(&f.view, "DELETE", LAN, "FAKE-9").await, StatusCode::NOT_FOUND);
    assert_eq!(vehicle(&f.view, "POST", LTE, "CAR-1").await, StatusCode::FORBIDDEN);
    // What a form on another site could send.
    let form = send_as(
        &f.view,
        "POST",
        "/api/vehicles",
        LAN,
        "text/plain",
        json!({"id": "CAR-1"}).to_string(),
    );
    assert_eq!(form.await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(listed(&f.view).await.is_empty());

    // Typed the way the client displays an ID, in groups.
    assert_eq!(vehicle(&f.view, "POST", LAN, " CAR -1 ").await, StatusCode::NO_CONTENT);
    assert_eq!(vehicle(&f.view, "POST", LAN, "CAR-1").await, StatusCode::NO_CONTENT);
    assert_eq!(listed(&f.view).await.len(), 1);
}

#[tokio::test]
async fn upgrade_keeps_marked_vehicles_and_drops_reports_kept_for_every_device() {
    let f = fixture(300).await;
    let dir = f._dir.path();
    let old_path = dir.join("old.sqlite3");
    let mut old = SqliteConnectOptions::new()
        .filename(&old_path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for sql in [
        "create table device (
            id text primary key not null, uuid blob not null, hostname text, os text, version text,
            username text, cpu text, memory text, sysinfo_at integer, heartbeat_at integer,
            heartbeat_ip text, ver integer, conns integer
        ) without rowid",
        "create table device_kind (guid blob primary key not null, kind text not null) without rowid",
        "insert into device_kind (guid, kind) values (cast('g1' as blob), 'vehicle'), (cast('g2' as blob), 'pc')",
        "insert into device (id, uuid, hostname) values ('CAR-2', cast('machine-uuid-2' as blob), 'kim-pc')",
    ] {
        sqlx::query(sql).execute(&mut old).await.unwrap();
    }
    old.close().await.unwrap();

    let store = Store::open(&old_path, &dir.join("db_v2.sqlite3")).await.unwrap();
    let devices = store.list(unix_now(), 60).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, "CAR-1");
    // The PC's old report must not come back if it is registered by mistake.
    assert!(store.add_vehicle("CAR-2").await.unwrap());
    assert_eq!(store.list(unix_now(), 60).await.unwrap()[1].hostname, None);
}
