use serde::Serialize;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous},
    ConnectOptions, Row, SqlitePool,
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

const MAX_FIELD_CHARS: usize = 200;

pub struct Store {
    own: SqlitePool,
    hbbs: SqlitePool,
}

#[derive(Default)]
pub struct SysInfo {
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub username: String,
    pub cpu: String,
    pub memory: String,
}

#[derive(Serialize, Debug)]
pub struct Device {
    pub id: String,
    pub created_at: String,
    pub ip: String,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub version: Option<String>,
    pub username: Option<String>,
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub sysinfo_at: Option<i64>,
    pub heartbeat_at: Option<i64>,
    pub heartbeat_ip: Option<String>,
    pub conns: i64,
    pub online: bool,
}

impl Store {
    pub async fn open(own: &Path, hbbs: &Path) -> Result<Self, sqlx::Error> {
        let mut own_options = SqliteConnectOptions::new()
            .filename(own)
            .create_if_missing(true)
            .synchronous(SqliteSynchronous::Normal);
        let mut hbbs_options = SqliteConnectOptions::new().filename(hbbs).read_only(true);
        // sqlx logs every statement at info by default, which here means every request.
        own_options.disable_statement_logging();
        hbbs_options.disable_statement_logging();
        let own = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(own_options)
            .await?;
        sqlx::query(
            "create table if not exists device (
                id text primary key not null,
                uuid blob not null,
                hostname text,
                os text,
                version text,
                username text,
                cpu text,
                memory text,
                sysinfo_at integer,
                heartbeat_at integer,
                heartbeat_ip text,
                ver integer,
                conns integer
            ) without rowid",
        )
        .execute(&own)
        .await?;
        // The devices an operator registered as vehicles. Keyed by the hbbs peer
        // guid, which stays the same when a device changes its ID.
        sqlx::query("create table if not exists vehicle (guid blob primary key not null) without rowid")
            .execute(&own)
            .await?;
        // An earlier version kept every device's reports and a vehicle/PC mark.
        // Keep the vehicles, and drop the reports because they include PCs;
        // vehicles send theirs again within minutes.
        let marks = sqlx::query("select 1 from sqlite_master where type = 'table' and name = 'device_kind'")
            .fetch_optional(&own)
            .await?;
        if marks.is_some() {
            let mut tx = own.begin().await?;
            sqlx::query("insert or ignore into vehicle (guid) select guid from device_kind where kind = 'vehicle'")
                .execute(&mut tx)
                .await?;
            sqlx::query("delete from device").execute(&mut tx).await?;
            sqlx::query("drop table device_kind").execute(&mut tx).await?;
            tx.commit().await?;
        }
        // hbbs may not have created its database yet, so connect on first use.
        let hbbs = SqlitePoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_lazy_with(hbbs_options);
        Ok(Self { own, hbbs })
    }

    /// Whether hbbs has this ID with the same UUID and it is a registered
    /// vehicle. A device that `declared` itself a vehicle is registered first.
    pub async fn is_vehicle(&self, id: &str, uuid: &[u8], declared: bool) -> Result<bool, sqlx::Error> {
        if uuid.is_empty() {
            return Ok(false);
        }
        let row = sqlx::query("select guid, uuid from peer where id = ?")
            .bind(id)
            .fetch_optional(&self.hbbs)
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        if row.try_get::<Vec<u8>, _>("uuid")? != uuid {
            return Ok(false);
        }
        let guid: Vec<u8> = row.try_get("guid")?;
        if declared {
            sqlx::query("insert or ignore into vehicle (guid) values (?)")
                .bind(guid)
                .execute(&self.own)
                .await?;
            return Ok(true);
        }
        let vehicle = sqlx::query("select 1 from vehicle where guid = ?")
            .bind(guid)
            .fetch_optional(&self.own)
            .await?;
        Ok(vehicle.is_some())
    }

    async fn peer_guid(&self, id: &str) -> Result<Option<Vec<u8>>, sqlx::Error> {
        let row = sqlx::query("select guid from peer where id = ?")
            .bind(id)
            .fetch_optional(&self.hbbs)
            .await?;
        row.map(|row| row.try_get(0)).transpose()
    }

    /// Registers a device as a vehicle. Returns false if hbbs has no such ID.
    pub async fn add_vehicle(&self, id: &str) -> Result<bool, sqlx::Error> {
        let Some(guid) = self.peer_guid(id).await? else {
            return Ok(false);
        };
        sqlx::query("insert or ignore into vehicle (guid) values (?)")
            .bind(guid)
            .execute(&self.own)
            .await?;
        Ok(true)
    }

    /// Takes a device off the vehicles, along with what it reported. Returns
    /// false if hbbs has no such ID.
    pub async fn remove_vehicle(&self, id: &str) -> Result<bool, sqlx::Error> {
        let Some(guid) = self.peer_guid(id).await? else {
            return Ok(false);
        };
        let mut tx = self.own.begin().await?;
        sqlx::query("delete from vehicle where guid = ?")
            .bind(guid)
            .execute(&mut tx)
            .await?;
        sqlx::query("delete from device where id = ?")
            .bind(id)
            .execute(&mut tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn record_heartbeat(
        &self,
        id: &str,
        uuid: &[u8],
        ip: &str,
        ver: i64,
        conns: i64,
        now: i64,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.own.begin().await?;
        // The ID now belongs to another machine: drop what the old one reported.
        sqlx::query("delete from device where id = ? and uuid <> ?")
            .bind(id)
            .bind(uuid)
            .execute(&mut tx)
            .await?;
        sqlx::query(
            "insert into device (id, uuid, heartbeat_at, heartbeat_ip, ver, conns)
             values (?, ?, ?, ?, ?, ?)
             on conflict(id) do update set
                heartbeat_at = excluded.heartbeat_at,
                heartbeat_ip = excluded.heartbeat_ip,
                ver = excluded.ver,
                conns = excluded.conns",
        )
        .bind(id)
        .bind(uuid)
        .bind(now)
        .bind(ip)
        .bind(ver)
        .bind(conns)
        .execute(&mut tx)
        .await?;
        tx.commit().await
    }

    pub async fn record_sysinfo(
        &self,
        id: &str,
        uuid: &[u8],
        info: &SysInfo,
        now: i64,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.own.begin().await?;
        sqlx::query("delete from device where id = ? and uuid <> ?")
            .bind(id)
            .bind(uuid)
            .execute(&mut tx)
            .await?;
        sqlx::query(
            "insert into device (id, uuid, hostname, os, version, username, cpu, memory, sysinfo_at)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?)
             on conflict(id) do update set
                hostname = excluded.hostname,
                os = excluded.os,
                version = excluded.version,
                username = excluded.username,
                cpu = excluded.cpu,
                memory = excluded.memory,
                sysinfo_at = excluded.sysinfo_at",
        )
        .bind(id)
        .bind(uuid)
        .bind(clip(&info.hostname))
        .bind(clip(&info.os))
        .bind(clip(&info.version))
        .bind(clip(&info.username))
        .bind(clip(&info.cpu))
        .bind(clip(&info.memory))
        .bind(now)
        .execute(&mut tx)
        .await?;
        tx.commit().await
    }

    /// The hbbs peers registered as vehicles, with what that same machine (ID
    /// and UUID both matching) reported here. Other peers are left out entirely.
    pub async fn list(&self, now: i64, online_secs: i64) -> Result<Vec<Device>, sqlx::Error> {
        let mut reported = HashMap::new();
        let rows = sqlx::query(
            "select id, uuid, hostname, os, version, username, cpu, memory,
                    sysinfo_at, heartbeat_at, heartbeat_ip, ver, conns
             from device",
        )
        .fetch_all(&self.own)
        .await?;
        for row in rows {
            reported.insert(row.try_get::<String, _>("id")?, row);
        }
        let mut vehicles: HashSet<Vec<u8>> = HashSet::new();
        for row in sqlx::query("select guid from vehicle").fetch_all(&self.own).await? {
            vehicles.insert(row.try_get("guid")?);
        }
        let peers = sqlx::query(
            "select guid, id, uuid, cast(created_at as text) as created_at, info
             from peer order by id",
        )
        .fetch_all(&self.hbbs)
        .await?;
        let mut devices = Vec::with_capacity(vehicles.len());
        for peer in peers {
            if !vehicles.contains(&peer.try_get::<Vec<u8>, _>("guid")?) {
                continue;
            }
            let id: String = peer.try_get("id")?;
            let uuid: Vec<u8> = peer.try_get("uuid")?;
            let created_at: Option<String> = peer.try_get("created_at")?;
            let info: String = peer.try_get("info")?;
            let mut device = Device {
                created_at: created_at
                    .map(|t| format!("{}Z", t.replacen(' ', "T", 1)))
                    .unwrap_or_default(),
                ip: registered_ip(&info),
                id,
                hostname: None,
                os: None,
                version: None,
                username: None,
                cpu: None,
                memory: None,
                sysinfo_at: None,
                heartbeat_at: None,
                heartbeat_ip: None,
                conns: 0,
                online: false,
            };
            if let Some(row) = reported.get(&device.id) {
                if row.try_get::<Vec<u8>, _>("uuid")? == uuid {
                    device.hostname = text(row, "hostname")?;
                    device.os = text(row, "os")?;
                    device.username = text(row, "username")?;
                    device.cpu = text(row, "cpu")?;
                    device.memory = text(row, "memory")?;
                    device.sysinfo_at = row.try_get("sysinfo_at")?;
                    device.heartbeat_at = row.try_get("heartbeat_at")?;
                    device.heartbeat_ip = text(row, "heartbeat_ip")?;
                    device.version = match text(row, "version")? {
                        Some(version) => Some(version),
                        None => row.try_get::<Option<i64>, _>("ver")?.and_then(version_text),
                    };
                    device.online = device
                        .heartbeat_at
                        .map(|at| now - at <= online_secs)
                        .unwrap_or(false);
                    if device.online {
                        device.conns = row.try_get::<Option<i64>, _>("conns")?.unwrap_or(0);
                    }
                }
            }
            devices.push(device);
        }
        Ok(devices)
    }
}

fn text(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<Option<String>, sqlx::Error> {
    Ok(row
        .try_get::<Option<String>, _>(column)?
        .filter(|s| !s.is_empty()))
}

fn clip(s: &str) -> String {
    s.chars().take(MAX_FIELD_CHARS).collect()
}

fn registered_ip(info: &str) -> String {
    let ip = serde_json::from_str::<serde_json::Value>(info)
        .ok()
        .and_then(|v| v["ip"].as_str().map(str::to_owned))
        .unwrap_or_default();
    match ip.strip_prefix("::ffff:") {
        Some(v4) if v4.contains('.') => v4.to_owned(),
        _ => ip,
    }
}

/// Inverse of `hbb_common::get_version_number`: 1.5.3 is sent as 1005030.
fn version_text(n: i64) -> Option<String> {
    if n <= 0 {
        return None;
    }
    Some(format!(
        "{}.{}.{}",
        n / 1_000_000,
        n / 1000 % 1000,
        n % 1000 / 10
    ))
}
