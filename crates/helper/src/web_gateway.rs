use std::{
    fs::{self, File, TryLockError},
    io,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use vilicus_protocol::{WebGatewayInfo, WebUiStatus};

type Lookup = tokio::sync::OnceCell<Option<WebGatewayInfo>>;

/// Concurrent member connections can ask the same helper to read and probe its advert.
#[derive(Default)]
pub(crate) struct GatewayLookups {
    pending: Mutex<Option<(WebUiStatus, Weak<Lookup>)>>,
}

impl GatewayLookups {
    fn pending(&self, status: &WebUiStatus) -> Arc<Lookup> {
        let mut pending = self.pending.lock().unwrap();
        if let Some((previous, lookup)) = pending.as_ref()
            && previous == status
            && let Some(lookup) = lookup.upgrade()
            && lookup.get().is_none()
        {
            return lookup;
        }
        let lookup = Arc::new(Lookup::new());
        *pending = Some((status.clone(), Arc::downgrade(&lookup)));
        lookup
    }

    pub(crate) async fn lookup(&self, status: WebUiStatus) -> Option<WebGatewayInfo> {
        self.pending(&status)
            .get_or_init(|| async move {
                tokio::task::spawn_blocking(move || current(&crate::config::config_dir(), &status))
                    .await
                    .ok()
                    .flatten()
            })
            .await
            .clone()
    }
}

fn lease_path(dir: &Path, listen: SocketAddr) -> PathBuf {
    dir.join(format!(
        "web-advert-{}.lock",
        listen.to_string().replace(':', "_")
    ))
}

/// Keep this handle while advertising. The OS releases the lock even after a crash.
pub fn hold(dir: &Path, listen: SocketAddr) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lease_path(dir, listen))?;
    file.lock()?;
    Ok(file)
}

pub fn current(dir: &Path, status: &WebUiStatus) -> Option<WebGatewayInfo> {
    let info: WebGatewayInfo =
        serde_json::from_slice(&fs::read(dir.join("web-advert.json")).ok()?).ok()?;
    if info.pairing_verifier.is_none() {
        if matches!(status, WebUiStatus::Running { listen, .. } if *listen == info.listen) {
            return Some(info);
        }
        // Standalone gateways from before the lease protocol only wrote the address.
        let ip = info.listen.ip();
        if !ip.is_loopback() && !if_addrs::get_if_addrs().ok()?.iter().any(|a| a.ip() == ip) {
            return None;
        }
        TcpStream::connect_timeout(&info.listen, Duration::from_millis(250)).ok()?;
        return Some(info);
    }
    let file = File::options()
        .read(true)
        .write(true)
        .open(lease_path(dir, info.listen))
        .ok()?;
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)).then_some(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use vilicus_protocol::Uuid;

    #[test]
    fn only_overlapping_lookups_with_the_same_status_share_a_probe() {
        let lookups = GatewayLookups::default();
        let first = lookups.pending(&WebUiStatus::Disabled);
        assert!(Arc::ptr_eq(
            &first,
            &lookups.pending(&WebUiStatus::Disabled)
        ));
        first.set(None).unwrap();
        let next = lookups.pending(&WebUiStatus::Disabled);
        assert!(!Arc::ptr_eq(&first, &next));
        let running = WebUiStatus::Running {
            listen: "127.0.0.1:8000".parse().unwrap(),
            origin: None,
        };
        assert!(!Arc::ptr_eq(&next, &lookups.pending(&running)));
    }

    #[test]
    fn legacy_standalone_advert_is_discoverable_only_while_listening() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let legacy = serde_json::json!({
            "network_id": Uuid::new_v4(), "machine_id": Uuid::new_v4(),
            "listen": addr, "devices": []
        });
        fs::write(dir.path().join("web-advert.json"), legacy.to_string()).unwrap();
        let info = current(dir.path(), &WebUiStatus::Disabled).unwrap();
        assert_eq!(info.listen, addr);
        assert!(info.pairing_verifier.is_none());
        drop(listener);
        assert!(current(dir.path(), &WebUiStatus::Disabled).is_none());
    }
}
