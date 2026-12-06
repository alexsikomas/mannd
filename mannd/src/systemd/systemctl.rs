use zbus::{Connection, OwnedObjectPath, Proxy};

const SYSTEMD_BUS: &str = "org.freedesktop.systemd1";

pub async fn is_service_active(conn: &Connection, service: &str) -> Option<bool> {
    let manager = Proxy::new(
        conn,
        SYSTEMD_BUS,
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )
    .await
    .ok()?;
    let unit_path: OwnedObjectPath = manager
        .call("GetUnit", &format!("{service}.service"))
        .await
        .ok()?;
    let unit = Proxy::new(
        conn,
        SYSTEMD_BUS,
        unit_path,
        "org.freedesktop.systemd1.Unit",
    )
    .await
    .ok()?;
    let state: String = unit.get_property("ActiveState").await.ok()?;
    Some(state == "active")
}
