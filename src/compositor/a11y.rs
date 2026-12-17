use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use zbus::OwnedObjectPath;

use crate::protocol::{runtime_dir, AccessibleElement};

// AT-SPI2 state bit indices from atspi-constants.h
const ATSPI_STATE_ENABLED: u32 = 8;
const ATSPI_STATE_SENSITIVE: u32 = 24;
const ATSPI_STATE_SHOWING: u32 = 25;
const ATSPI_STATE_VISIBLE: u32 = 30;

// ATSPI_COORD_TYPE_WINDOW = 1 (logical coordinates relative to toplevel window)
const ATSPI_COORD_TYPE_WINDOW: u32 = 1;

pub struct A11yBus {
    pub address: String,
    dbus_child: Option<Child>,
    registry_child: Option<Child>,
    socket_path: Option<PathBuf>,
}

impl Drop for A11yBus {
    fn drop(&mut self) {
        if let Some(mut child) = self.registry_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut child) = self.dbus_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl A11yBus {
    /// Connects to the host AT-SPI2 accessibility bus if available; otherwise starts a private
    /// `dbus-daemon` + `at-spi2-registryd` pair for the compositor so AT-SPI2 works out-of-the-box.
    pub fn init() -> Option<Self> {
        if let Ok(explicit) = std::env::var("AT_SPI_BUS_ADDRESS") {
            if !explicit.is_empty() {
                info!(address = %explicit, "using inherited AT_SPI_BUS_ADDRESS");
                return Some(Self {
                    address: explicit,
                    dbus_child: None,
                    registry_child: None,
                    socket_path: None,
                });
            }
        }

        if let Some(host_addr) = query_host_a11y_bus_address() {
            info!(address = %host_addr, "connected to host org.a11y.Bus");
            return Some(Self {
                address: host_addr,
                dbus_child: None,
                registry_child: None,
                socket_path: None,
            });
        }

        Self::spawn_private_bus()
    }

    fn spawn_private_bus() -> Option<Self> {
        let sock = runtime_dir().join(format!("wayroom-a11y-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let address = format!("unix:path={}", sock.display());

        let mut dbus_cmd = Command::new("dbus-daemon");
        dbus_cmd
            .args(["--session", "--nofork", "--address", &address])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            dbus_cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut dbus_child = match dbus_cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                debug!("could not spawn private dbus-daemon for AT-SPI2: {err}");
                return None;
            }
        };

        let deadline = Instant::now() + Duration::from_secs(2);
        while !sock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !sock.exists() {
            warn!("private AT-SPI2 dbus-daemon socket did not appear");
            let _ = dbus_child.kill();
            let _ = dbus_child.wait();
            return None;
        }

        let registry_child = find_atspi_registryd().and_then(|bin| {
            let mut reg_cmd = Command::new(&bin);
            reg_cmd
                .env("AT_SPI_BUS_ADDRESS", &address)
                .env("DBUS_SESSION_BUS_ADDRESS", &address)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            unsafe {
                reg_cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
            reg_cmd
                .spawn()
                .map_err(|err| {
                    debug!("failed spawning {}: {err}", bin.display());
                    err
                })
                .ok()
        });

        info!(
            address = %address,
            registryd = registry_child.is_some(),
            "started private AT-SPI2 accessibility bus for wayroom"
        );

        Some(Self {
            address,
            dbus_child: Some(dbus_child),
            registry_child,
            socket_path: Some(sock),
        })
    }
}

pub fn query_host_a11y_bus_address() -> Option<String> {
    zbus::block_on(host_bus_address())
}

async fn host_bus_address() -> Option<String> {
    let conn = zbus::connection::Builder::session()
        .method_timeout(Duration::from_millis(500))
        .build()
        .await
        .ok()?;
    let reply = conn
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await
        .ok()?;
    let addr: String = reply.body().deserialize().ok()?;
    if addr.is_empty() {
        None
    } else {
        Some(addr)
    }
}

pub fn find_atspi_registryd() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("WAYROOM_ATSPI_REGISTRYD") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Some(p);
        }
    }
    for candidate in [
        "/run/current-system/sw/libexec/at-spi2-registryd",
        "/usr/libexec/at-spi2-registryd",
        "/usr/lib/at-spi2-registryd",
        "/usr/lib/at-spi2-core/at-spi2-registryd",
        "/usr/lib64/at-spi2-registryd",
        "/usr/lib/x86_64-linux-gnu/at-spi2-registryd",
        "/usr/lib/aarch64-linux-gnu/at-spi2-registryd",
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join("at-spi2-registryd");
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    None
}

fn has_state(states: &[u32], bit: u32) -> bool {
    states
        .get((bit / 32) as usize)
        .is_some_and(|word| (word & (1u32 << (bit % 32))) != 0)
}

fn role_label_and_prio(role_id: u32) -> (&'static str, u8) {
    match role_id {
        29 => ("label", 3),
        35 => ("menu item", 0),
        8 | 9 => ("check menu item", 0),
        44 | 45 => ("radio menu item", 0),
        42 | 43 | 132 => ("button", 1),
        62 => ("toggle button", 1),
        129 => ("menu button", 1),
        11 => ("combo box", 1),
        7 => ("check box", 1),
        61 | 79 | 85 | 60 | 39 | 40 => ("text", 1),
        36 | 37 => ("tab", 2),
        30 | 32 | 90 | 91 => ("item", 2),
        54 | 56 => ("cell", 2),
        26 | 13 => ("icon", 2),
        86 | 88 => ("link", 2),
        50 | 51 => ("slider", 2),
        52 => ("spin button", 2),
        _ => ("control", 2),
    }
}

type AtspiCacheItem = (
    (String, OwnedObjectPath),
    (String, OwnedObjectPath),
    (String, OwnedObjectPath),
    i32,
    i32,
    Vec<String>,
    String,
    u32,
    String,
    Vec<u32>,
);

/// Queries visible interactive AT-SPI2 elements for `target_pid` in logical window coordinates.
/// Apply the selector before fetching geometry and limiting the response.
pub fn query_elements_for_pid(
    a11y_addr: &str,
    target_pid: i32,
    title: &str,
    window_id: u64,
    max_elements: usize,
    matches: impl Fn(&AccessibleElement) -> bool,
) -> Vec<AccessibleElement> {
    zbus::block_on(elements_for_pid(
        a11y_addr,
        target_pid,
        title,
        window_id,
        max_elements,
        matches,
    ))
}

type Candidate = (u8, String, OwnedObjectPath, String, &'static str, bool);

// Qt can expose an empty legacy cache and Chromium can omit Cache entirely.
async fn walk_accessibles(
    conn: &zbus::Connection,
    bus: &str,
    title: &str,
    deadline: Instant,
    out: &mut Vec<Candidate>,
) {
    const AX: &str = "org.a11y.atspi.Accessible";
    async fn name(conn: &zbus::Connection, bus: &str, path: &str) -> Option<String> {
        let reply = conn
            .call_method(
                Some(bus),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(AX, "Name"),
            )
            .await
            .ok()?;
        String::try_from(reply.body().deserialize::<zbus::OwnedVariant>().ok()?).ok()
    }
    async fn children(conn: &zbus::Connection, bus: &str, path: &str) -> Vec<OwnedObjectPath> {
        let Ok(reply) = conn
            .call_method(Some(bus), path, Some(AX), "GetChildren", &())
            .await
        else {
            return vec![];
        };
        reply
            .body()
            .deserialize::<Vec<(String, OwnedObjectPath)>>()
            .unwrap_or_default()
            .into_iter()
            .filter(|(owner, _)| owner.is_empty() || owner == bus)
            .map(|(_, p)| p)
            .take(512)
            .collect()
    }
    let mut root = None;
    for window in children(conn, bus, "/org/a11y/atspi/accessible/root").await {
        if Instant::now() >= deadline {
            return;
        }
        if name(conn, bus, window.as_str()).await.as_deref() == Some(title)
            && root.replace(window).is_some()
        {
            return;
        }
    }
    let Some(root) = root else { return };
    let mut queue = std::collections::VecDeque::from([root]);
    let mut seen = std::collections::HashSet::new();
    while let Some(node) = queue.pop_front() {
        if seen.len() >= 512
            || deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(120)
        {
            break;
        }
        if !seen.insert(node.clone()) {
            continue;
        }
        let p = node.as_str();
        queue.extend(
            children(conn, bus, p)
                .await
                .into_iter()
                .take(512 - queue.len()),
        );
        let label = name(conn, bus, p).await.filter(|s| !s.trim().is_empty());
        let Ok(msg) = conn
            .call_method(Some(bus), p, Some(AX), "GetRole", &())
            .await
        else {
            continue;
        };
        let Ok(role) = msg.body().deserialize::<u32>() else {
            continue;
        };
        let label = match label {
            Some(label) => label,
            None if role == 35 => match menu_label(conn, bus, p).await {
                Some(t) => t,
                None => continue,
            },
            None => continue,
        };
        let (role_name, prio) = role_label_and_prio(role);
        if role_name == "control" {
            continue;
        }
        let Ok(msg) = conn
            .call_method(Some(bus), p, Some(AX), "GetState", &())
            .await
        else {
            continue;
        };
        let Ok(states) = msg.body().deserialize::<Vec<u32>>() else {
            continue;
        };
        if !has_state(&states, ATSPI_STATE_SHOWING) && !has_state(&states, ATSPI_STATE_VISIBLE) {
            continue;
        }
        let enabled =
            has_state(&states, ATSPI_STATE_ENABLED) || has_state(&states, ATSPI_STATE_SENSITIVE);
        out.push((prio, bus.to_owned(), node, label, role_name, enabled));
    }
}

// ATSPI_RELATION_LABELLED_BY points to a separate text object in GTK menus.
const LABELLED_BY: u32 = 2;
async fn menu_label(conn: &zbus::Connection, bus: &str, path: &str) -> Option<String> {
    let msg = conn
        .call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetRelationSet",
            &(),
        )
        .await
        .ok()?;
    let relations = msg
        .body()
        .deserialize::<Vec<(u32, Vec<(String, OwnedObjectPath)>)>>()
        .ok()?;
    let (_, labels) = relations.into_iter().find(|r| r.0 == LABELLED_BY)?;
    let [(owner, label)] = labels.as_slice() else {
        return None;
    };
    if !owner.is_empty() && owner != bus {
        return None;
    }
    let text = conn
        .call_method(
            Some(bus),
            label.as_str(),
            Some("org.a11y.atspi.Text"),
            "GetText",
            &(0i32, 512i32),
        )
        .await
        .ok()?
        .body()
        .deserialize::<String>()
        .ok()?;
    (!text.trim().is_empty()).then_some(text)
}

async fn elements_for_pid(
    a11y_addr: &str,
    target_pid: i32,
    title: &str,
    window_id: u64,
    max_elements: usize,
    matches: impl Fn(&AccessibleElement) -> bool,
) -> Vec<AccessibleElement> {
    if target_pid <= 0 || max_elements == 0 {
        return Vec::new();
    }
    let deadline = Instant::now() + Duration::from_millis(450);
    let Ok(conn) = zbus::connection::Builder::address(a11y_addr)
        .method_timeout(Duration::from_millis(120))
        .build()
        .await
    else {
        return Vec::new();
    };

    // Fetch registered applications from the AT-SPI2 registry root.
    let apps: Vec<(String, OwnedObjectPath)> = match conn
        .call_method(
            Some("org.a11y.atspi.Registry"),
            "/org/a11y/atspi/accessible/root",
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        )
        .await
    {
        Ok(msg) => msg.body().deserialize().unwrap_or_default(),
        Err(_) => return Vec::new(),
    };

    // Match the bus connection belonging to target_pid.
    let mut matched_buses = Vec::new();
    for (bus_name, _path) in apps {
        if Instant::now() >= deadline {
            break;
        }
        if let Ok(msg) = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(bus_name.as_str(),),
            )
            .await
        {
            if let Ok(pid) = msg.body().deserialize::<u32>() {
                if pid as i32 == target_pid && !matched_buses.contains(&bus_name) {
                    matched_buses.push(bus_name);
                }
            }
        }
    }

    if matched_buses.is_empty() {
        return Vec::new();
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    for bus in &matched_buses {
        if Instant::now() >= deadline {
            break;
        }
        let items = conn
            .call_method(
                Some(bus.as_str()),
                "/org/a11y/atspi/cache",
                Some("org.a11y.atspi.Cache"),
                "GetItems",
                &(),
            )
            .await
            .ok()
            .and_then(|msg| msg.body().deserialize::<Vec<AtspiCacheItem>>().ok())
            .unwrap_or_default();
        if items.is_empty() {
            walk_accessibles(&conn, bus, title, deadline, &mut candidates).await;
            continue;
        }
        let roots: Vec<_> = items
            .iter()
            .filter(|i| matches!(i.7, 16 | 23 | 69))
            .collect();
        let matching: Vec<_> = roots.iter().filter(|i| i.6 == title).collect();
        let root = match matching.as_slice() {
            [r] => r.0 .1.clone(),
            [] if roots.len() == 1 && roots[0].6.is_empty() => roots[0].0 .1.clone(),
            _ => continue,
        };
        // GTK registers descendants lazily. Walk only the requested window,
        // with a bounded queue, before reading its populated cache.
        let mut items = items;
        if max_elements > 45 {
            // The cache already identifies leaves. Enumerate unknown nodes and
            // containers only, so hidden descendants cannot re-enter via stale parents.
            let leaves: std::collections::HashSet<_> =
                items.iter().filter(|i| i.4 == 0).map(|i| &i.0 .1).collect();
            let mut queue = std::collections::VecDeque::from([root.clone()]);
            let mut seen = std::collections::HashSet::new();
            while let Some(node) = queue.pop_front() {
                if seen.len() >= 512
                    || deadline.saturating_duration_since(Instant::now())
                        < Duration::from_millis(170)
                {
                    break;
                }
                if !seen.insert(node.clone()) {
                    continue;
                }
                if leaves.contains(&node) {
                    continue;
                }
                if let Ok(msg) = conn
                    .call_method(
                        Some(bus.as_str()),
                        node.as_str(),
                        Some("org.a11y.atspi.Accessible"),
                        "GetChildren",
                        &(),
                    )
                    .await
                {
                    if let Ok(children) = msg.body().deserialize::<Vec<(String, OwnedObjectPath)>>()
                    {
                        for (owner, path) in children.into_iter().take(512 - queue.len()) {
                            if owner.is_empty() || owner == *bus {
                                queue.push_back(path)
                            }
                        }
                    }
                }
            }
            if let Ok(msg) = conn
                .call_method(
                    Some(bus.as_str()),
                    "/org/a11y/atspi/cache",
                    Some("org.a11y.atspi.Cache"),
                    "GetItems",
                    &(),
                )
                .await
            {
                if let Ok(full) = msg.body().deserialize::<Vec<AtspiCacheItem>>() {
                    items = full
                }
            }
            items.retain(|i| seen.contains(&i.0 .1));
        }
        let parents: std::collections::HashMap<_, _> = items
            .iter()
            .map(|i| (i.0 .1.clone(), (i.2 .1.clone(), i.4)))
            .collect();
        for ((item_bus, item_path), _, _, _, _, ifaces, name, role_id, desc, states) in items {
            let mut node = &item_path;
            for _ in 0..64 {
                if node == &root {
                    break;
                }
                let Some((parent, _)) = parents.get(node) else {
                    break;
                };
                // GTK keeps closed popovers in GetItems with SHOWING set,
                // but stops listing children on their inactive containers.
                if parents.get(parent).is_some_and(|(_, count)| *count == 0) {
                    break;
                }
                node = parent;
            }
            if node != &root {
                continue;
            }
            let has_component = ifaces.iter().any(|i| i == "org.a11y.atspi.Component");
            let is_interactive = ifaces.iter().any(|i| {
                i == "org.a11y.atspi.Action"
                    || i == "org.a11y.atspi.EditableText"
                    || i == "org.a11y.atspi.Selection"
            });
            if !has_component || (!is_interactive && role_id != 29) {
                continue;
            }
            if !states.is_empty()
                && !has_state(&states, ATSPI_STATE_SHOWING)
                && !has_state(&states, ATSPI_STATE_VISIBLE)
            {
                continue;
            }
            let label = if !name.trim().is_empty() {
                name.trim().to_string()
            } else if !desc.trim().is_empty() {
                desc.trim().to_string()
            } else if role_id == 35 && Instant::now() < deadline {
                let Some(text) = menu_label(&conn, bus, item_path.as_str()).await else {
                    continue;
                };
                text
            } else {
                continue;
            };
            let (role_name, prio) = role_label_and_prio(role_id);
            let enabled = has_state(&states, ATSPI_STATE_ENABLED)
                || has_state(&states, ATSPI_STATE_SENSITIVE);
            let target_bus = if item_bus.is_empty() {
                bus.clone()
            } else {
                item_bus
            };
            candidates.push((prio, target_bus, item_path, label, role_name, enabled));
        }
    }

    // Prioritize menu items first, then buttons/inputs, then list/tab items.
    candidates.sort_by_key(|c| c.0);

    let mut out = Vec::new();
    for (_prio, bus, path, label, role_name, enabled) in candidates {
        if out.len() >= max_elements || Instant::now() >= deadline {
            break;
        }
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        (window_id, target_pid, &bus, &path, &label, role_name).hash(&mut hash);
        let mut element = AccessibleElement {
            reference: format!("e{:016x}", hash.finish()),
            name: label,
            role: role_name.to_owned(),
            enabled,
            rect: [0; 4],
        };
        if !matches(&element) {
            continue;
        }
        if let Ok(ext_msg) = conn
            .call_method(
                Some(bus.as_str()),
                path.as_str(),
                Some("org.a11y.atspi.Component"),
                "GetExtents",
                &(ATSPI_COORD_TYPE_WINDOW,),
            )
            .await
        {
            if let Ok((x, y, w, h)) = ext_msg.body().deserialize::<(i32, i32, i32, i32)>() {
                if w > 0 && h > 0 && x >= 0 && y >= 0 {
                    element.rect = [x, y, w, h];
                    out.push(element);
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_bitmask_checks_expected_atspi_bits() {
        let mask = (1u32 << ATSPI_STATE_ENABLED) | (1u32 << ATSPI_STATE_SHOWING);
        assert!(has_state(&[mask, 0], ATSPI_STATE_ENABLED));
        assert!(has_state(&[mask, 0], ATSPI_STATE_SHOWING));
        assert!(!has_state(&[mask, 0], ATSPI_STATE_SENSITIVE));
        assert_eq!(role_label_and_prio(35), ("menu item", 0));
        assert_eq!(role_label_and_prio(43), ("button", 1));
        assert_eq!(role_label_and_prio(999), ("control", 2));
    }
}
