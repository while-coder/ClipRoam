//! Apple uses the system Bonjour daemon, so browsing the declared service does
//! not require iOS's restricted raw-multicast entitlement.
#[cfg(any(target_os = "macos", target_os = "ios"))]
#[path = "bonjour.rs"]
mod implementation;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(super) use implementation::{start, Discovery};

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
mod implementation {
    use super::super::*;
    #[cfg(target_os = "android")]
    use super::android_multicast;
    use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
    use tokio::sync::watch;
    pub(crate) struct Discovery {
        daemon: ServiceDaemon,
        scan: watch::Sender<()>,
    }
    impl Discovery {
        pub(crate) fn shutdown(self) {
            let _ = self.daemon.shutdown();
            #[cfg(target_os = "android")]
            android_multicast(false, None);
        }
        pub(crate) fn rescan(&self) -> Result<(), String> {
            self.scan.send(()).map_err(err)
        }
        pub(crate) fn advertise(
            &self,
            id: &str,
            receiver: Option<(&str, u16)>,
        ) -> Result<(), String> {
            if let Some((name, port)) = receiver {
                let (name, name2) = name_parts(name);
                let info = ServiceInfo::new(
                    SERVICE,
                    id,
                    &format!("{id}.local."),
                    "",
                    port,
                    [
                        ("name", name),
                        ("name2", name2),
                        ("id", id),
                        ("version", "1"),
                    ]
                    .as_slice(),
                )
                .map_err(err)?
                .enable_addr_auto();
                self.daemon.register(info).map_err(err)
            } else {
                self.daemon
                    .unregister(&format!("{id}.{SERVICE}"))
                    .map_err(err)?;
                Ok(())
            }
        }
    }
    pub(crate) fn start(service: &Arc<Service>) -> Result<Discovery, String> {
        let daemon = ServiceDaemon::new().map_err(err)?;
        let mut events = match daemon.browse(SERVICE) {
            Ok(events) => events,
            Err(e) => {
                let _ = daemon.shutdown();
                return Err(err(e));
            }
        };
        let weak = Arc::downgrade(service);
        let cancel = service.cancel.clone();
        let (scan, mut rescans) = watch::channel(());
        let browser = daemon.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    request = rescans.changed() => {
                        if request.is_err() { break; }
                        let Some(service) = weak.upgrade() else { break; };
                        match browser.stop_browse(SERVICE).and_then(|_| browser.browse(SERVICE)) {
                            Ok(receiver) => {
                                service.inner.lock().unwrap().peers.clear();
                                events = receiver;
                            }
                            Err(e) => { *service.discovery_error.lock().unwrap() = Some(format!("重新扫描失败，可手动连接：{e}")); break; }
                        }
                    }
                    event = events.recv_async() => {
                        let Some(service) = weak.upgrade() else { break; };
                        match event {
                            Ok(ServiceEvent::ServiceResolved(info)) => {
                                let Some(id) = info.get_property_val_str("id").and_then(device_id) else { continue; };
                                if id == service.id { continue; }
                                let name = info.get_property_val_str("name").unwrap_or("ClipRoam").chars()
                                    .chain(info.get_property_val_str("name2").unwrap_or_default().chars()).take(80).collect::<String>();
                                let peers = info.get_addresses().iter().filter_map(|ip| match ip { IpAddr::V4(ip) if !ip.is_loopback() => Some(Peer { id: id.clone(), address: format!("{ip}:{}", info.get_port()), name: name.clone() }), _ => None }).collect();
                                let mut inner = service.inner.lock().unwrap();
                                if inner.peers.len() < 128 || inner.peers.contains_key(info.get_fullname()) { inner.peers.insert(info.get_fullname().into(), peers); }
                            }
                            Ok(ServiceEvent::ServiceRemoved(_, fullname)) => { service.inner.lock().unwrap().peers.remove(&fullname); }
                            Err(e) => { *service.discovery_error.lock().unwrap() = Some(format!("自动发现失败，可手动连接：{e}")); break; }
                            _ => ()
                        }
                    }
                }
            }
        });
        #[cfg(target_os = "android")]
        android_multicast(true, Some(Arc::downgrade(service)));
        Ok(Discovery { daemon, scan })
    }
}
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub(super) use implementation::{start, Discovery};

#[cfg(target_os = "android")]
fn android_multicast(enabled: bool, service: Option<std::sync::Weak<super::Service>>) {
    tauri::wry::prelude::dispatch(move |env, activity, _| {
        let result = tauri::wry::prelude::find_class(
            env,
            activity,
            "com/whilecode/cliproam/LanDiscovery".into(),
        )
        .and_then(|class| {
            env.call_static_method(
                class,
                "setEnabled",
                "(Landroid/content/Context;Z)V",
                &[
                    jni::objects::JValue::Object(activity),
                    jni::objects::JValue::Bool(enabled.into()),
                ],
            )
            .map(|_| ())
        });
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        if let Err(e) = result {
            log::warn!("[lan] multicast lock failed: {e}");
            if let Some(service) = service.and_then(|s| s.upgrade()) {
                *service.discovery_error.lock().unwrap() =
                    Some("无法启用 Wi-Fi 自动发现，可手动输入 IP 连接".into());
            }
        }
    });
}
