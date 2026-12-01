use super::*;

struct Fixture {
    service: Arc<Service>,
    address: SocketAddr,
    certificate: Vec<u8>,
}
impl Fixture {
    async fn new() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root = std::env::temp_dir().join(format!("cliproam-lan-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["cliproam.local".into()]).unwrap();
        let certificate = cert.cert.der().to_vec();
        let tls = axum_server::tls_rustls::RustlsConfig::from_der(
            vec![certificate.clone()],
            cert.key_pair.serialize_der(),
        )
        .await
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let service = Arc::new(
            Service::new(
                Uuid::new_v4().to_string(),
                "测试设备".into(),
                root,
                Arc::default(),
            )
            .unwrap(),
        );
        {
            let mut slot = service.receiver.lock().await;
            start_receiver(&service, &mut slot, code(&certificate), listener, tls).unwrap();
        }
        Self {
            service,
            address,
            certificate,
        }
    }
    async fn wait_for_offer(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if self
                    .service
                    .inner
                    .lock()
                    .unwrap()
                    .pending
                    .values()
                    .any(|p| p.decision.is_some())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("incoming offer timed out");
    }

    async fn decide(&self, accept: bool) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                {
                    let mut inner = self.service.inner.lock().unwrap();
                    if let Some((id, pending)) =
                        inner.pending.iter_mut().find(|(_, p)| p.decision.is_some())
                    {
                        pending.decision.take().unwrap().send(accept).unwrap();
                        return id.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("incoming offer timed out")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.cancel.cancel();
        if let Ok(mut slot) = self.service.receiver.try_lock() {
            self.service.close_receiver(&mut slot);
        }
        let _ = std::fs::remove_dir_all(&self.service.root);
    }
}

#[test]
fn https_text_and_large_file_round_trip_with_consent() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let sender = Fixture::new().await;
        let name = "🚀".repeat(80);
        let slot = receiver.service.receiver.lock().await;
        receiver.service.set_name(name.clone(), slot.as_deref());
        drop(slot);
        sender.service.inner.lock().unwrap().peers.insert(
            "cached".into(),
            vec![Peer {
                id: receiver.service.id.clone(),
                name: "改名前".into(),
                address: receiver.address.to_string(),
            }],
        );
        let connected = connect(&sender.service, receiver.address.to_string())
            .await
            .unwrap();
        assert_eq!(connected.device.code, code(&receiver.certificate));
        assert_eq!(connected.device.id, receiver.service.id);
        assert_eq!(connected.device.name, name);
        assert_eq!(
            sender.service.inner.lock().unwrap().peers["cached"][0].name,
            name
        );
        let service = sender.service.clone();
        let id = connected.connection_id.clone();
        let task = tokio::spawn(async move {
            send(&service, id, Some("你好，局域网！".into()), None).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            receiver.service.inner.lock().unwrap().records.is_empty(),
            "No file is created before consent"
        );
        let receipt_id = receiver.decide(true).await;
        task.await.unwrap().unwrap();
        let incoming = receiver
            .service
            .history
            .page(
                &receiver.service.history_location,
                &format!("device:{}", sender.service.id),
                None,
            )
            .unwrap();
        let record = incoming
            .records
            .into_iter()
            .find(|record| record.id == receipt_id)
            .unwrap();
        assert_eq!(record.peer_id.as_deref(), Some(sender.service.id.as_str()));
        assert_eq!(record.text.as_deref(), Some("你好，局域网！"));
        assert!(record.path.is_none());
        let conversation = receiver
            .service
            .root
            .join("history")
            .join(format!("{}_{}", receiver.service.id, sender.service.id));
        assert_eq!(
            receiver
                .service
                .history
                .text(
                    &receiver.service.history_location,
                    &format!("device:{}", sender.service.id),
                    &receipt_id,
                )
                .unwrap(),
            "你好，局域网！"
        );
        assert!(conversation.join("message.jsonl").is_file());
        assert!(!conversation.join(&receipt_id).exists());
        // Larger than Axum's default body limit and our metadata limit. Use an
        // internal metadata filename to ensure payloads cannot overwrite receipts.
        let source = sender.service.root.join("receipt.json");
        let content = (0..3 * 1024 * 1024)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        tokio::fs::write(&source, &content).await.unwrap();
        let service = sender.service.clone();
        let connection = connected.connection_id;
        let task = tokio::spawn(async move {
            send(
                &service,
                connection,
                None,
                Some(source.to_string_lossy().into_owned()),
            )
            .await
        });
        let id = receiver.decide(true).await;
        task.await.unwrap().unwrap();
        let sent = sender
            .service
            .history
            .page(
                &sender.service.history_location,
                &format!("device:{}", receiver.service.id),
                None,
            )
            .unwrap()
            .records;
        let sent_file = sent.iter().find(|record| record.kind == "file").unwrap();
        assert_eq!(
            sent_file.peer_id.as_deref(),
            Some(receiver.service.id.as_str())
        );
        assert_eq!(sent_file.size, content.len() as u64);
        assert_eq!(
            tokio::fs::read(conversation.join("files/receipt.json"))
                .await
                .unwrap(),
            content
        );
        assert!(!conversation.join(&id).exists());
    });
}

#[test]
fn pending_file_does_not_block_other_files_or_queued_text() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let receiver = Fixture::new().await;
            let sender = Fixture::new().await;
            let connection = connect(&sender.service, receiver.address.to_string())
                .await
                .unwrap();
            let _reserved = sender
                .service
                .send_slots
                .acquire_many((MAX_TASKS - 2) as u32)
                .await
                .unwrap();
            let mut files = Vec::new();
            for name in ["first.txt", "second.txt"] {
                let path = sender.service.root.join(name);
                tokio::fs::write(&path, name.as_bytes()).await.unwrap();
                let service = sender.service.clone();
                let connection_id = connection.connection_id.clone();
                files.push(tokio::spawn(async move {
                    send(
                        &service,
                        connection_id,
                        None,
                        Some(path.to_string_lossy().into_owned()),
                    )
                    .await
                }));
            }
            let accept_named = |name: &'static str| {
                let service = receiver.service.clone();
                async move {
                    loop {
                        let accepted = {
                            let mut inner = service.inner.lock().unwrap();
                            inner
                                .pending
                                .values_mut()
                                .find(|pending| {
                                    pending.offer.name == name && pending.decision.is_some()
                                })
                                .and_then(|pending| pending.decision.take())
                                .map(|decision| decision.send(true).unwrap())
                        };
                        if accepted.is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            };
            loop {
                if receiver
                    .service
                    .inner
                    .lock()
                    .unwrap()
                    .pending
                    .values()
                    .filter(|p| p.decision.is_some())
                    .count()
                    == 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let service = sender.service.clone();
            let text = tokio::spawn(async move {
                send(
                    &service,
                    connection.connection_id,
                    Some("排队的文本".into()),
                    None,
                )
                .await
            });
            loop {
                if sender
                    .service
                    .inner
                    .lock()
                    .unwrap()
                    .records
                    .iter()
                    .any(|record| record.kind == "text" && record.status == "queued")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            accept_named("second.txt").await;
            files.pop().unwrap().await.unwrap().unwrap();
            accept_named("文本.txt").await;
            text.await.unwrap().unwrap();
            assert!(receiver
                .service
                .inner
                .lock()
                .unwrap()
                .pending
                .values()
                .any(|pending| pending.offer.name == "first.txt" && pending.decision.is_some()));
            accept_named("first.txt").await;
            files.pop().unwrap().await.unwrap().unwrap();
            let key = format!("device:{}", sender.service.id);
            assert_eq!(
                receiver
                    .service
                    .history
                    .page(&receiver.service.history_location, &key, None)
                    .unwrap()
                    .records
                    .len(),
                3
            );
        })
        .await
        .expect("parallel transfers or queue stalled");
    });
}

#[test]
fn disabling_receive_keeps_outgoing_connection_and_transfer() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let sender = Fixture::new().await;
        let connection = connect(&sender.service, receiver.address.to_string())
            .await
            .unwrap();
        let reverse = connect(&receiver.service, sender.address.to_string())
            .await
            .unwrap();
        let service = sender.service.clone();
        let connection_id = connection.connection_id.clone();
        let sending = tokio::spawn(async move {
            send(
                &service,
                connection_id,
                Some("发送途中关闭接收".into()),
                None,
            )
            .await
        });
        receiver.wait_for_offer().await;
        let service = receiver.service.clone();
        let incoming = tokio::spawn(async move {
            send(
                &service,
                reverse.connection_id,
                Some("等待接收".into()),
                None,
            )
            .await
        });
        sender.wait_for_offer().await;
        {
            let mut slot = sender.service.receiver.lock().await;
            sender.service.close_receiver(&mut slot);
            assert!(slot.is_none());
        }
        assert!(incoming.await.unwrap().is_err());
        assert!(sender.service.inner.lock().unwrap().pending.is_empty());
        tokio::time::timeout(Duration::from_secs(5), async {
            while tokio::net::TcpStream::connect(sender.address).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disabled receiver is still listening");
        receiver.decide(true).await;
        sending.await.unwrap().unwrap();

        let service = sender.service.clone();
        let sending = tokio::spawn(async move {
            send(
                &service,
                connection.connection_id,
                Some("接收关闭时仍可发送".into()),
                None,
            )
            .await
        });
        receiver.decide(true).await;
        sending.await.unwrap().unwrap();
        assert_eq!(
            sender
                .service
                .history
                .page(
                    &sender.service.history_location,
                    &format!("device:{}", receiver.service.id),
                    None
                )
                .unwrap()
                .records
                .len(),
            2
        );
    });
}

#[test]
fn cancelling_a_file_stops_upload_and_removes_partial_content() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let sender = Fixture::new().await;
        let connected = connect(&sender.service, receiver.address.to_string())
            .await
            .unwrap();
        let connection =
            sender.service.inner.lock().unwrap().connections[&connected.connection_id].clone();
        for remote_cancel in [false, true] {
            let offer = Offer {
                sender: "文件发送方".into(),
                sender_id: Some(sender.service.id.clone()),
                kind: "file".into(),
                name: "stalled.bin".into(),
                size: 4096,
            };
            let request = connection
                .client
                .post(format!("{}/v1/offers", connection.base))
                .json(&offer);
            let decision = tokio::spawn(async move {
                small_json::<Permit>(request.send().await.unwrap())
                    .await
                    .unwrap()
            });
            let id = receiver.decide(true).await;
            let permit = decision.await.unwrap();
            let url = format!("{}/v1/upload/{id}", connection.base);
            let body = futures_util::stream::iter([Ok::<_, std::io::Error>(
                axum::body::Bytes::from_static(b"partial"),
            )])
            .chain(futures_util::stream::pending());
            let request = connection
                .client
                .put(&url)
                .bearer_auth(&permit.token)
                .body(reqwest::Body::wrap_stream(body));
            let transfer = tokio::spawn(async move { request.send().await.unwrap().status() });
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if receiver
                        .service
                        .inner
                        .lock()
                        .unwrap()
                        .records
                        .iter()
                        .any(|record| record.id == id && record.transferred > 0)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if remote_cancel {
                assert_eq!(
                    connection
                        .client
                        .delete(&url)
                        .bearer_auth("wrong token")
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::FORBIDDEN
                );
                assert_eq!(
                    connection
                        .client
                        .delete(&url)
                        .bearer_auth(&permit.token)
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::NO_CONTENT
                );
            } else {
                receiver.service.inner.lock().unwrap().transfers[&id]
                    .cancel
                    .cancel();
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), transfer)
                    .await
                    .unwrap()
                    .unwrap(),
                StatusCode::CONFLICT
            );
            let record = receiver
                .service
                .history
                .page(
                    &receiver.service.history_location,
                    &format!("device:{}", sender.service.id),
                    None,
                )
                .unwrap()
                .records
                .into_iter()
                .find(|record| record.id == id)
                .unwrap();
            assert_eq!(record.status, "cancelled");
            assert!(!receiver
                .service
                .history_location
                .partial()
                .join(format!("{id}.part"))
                .exists());
            assert!(record.path.is_none());
        }
    });
}

#[test]
fn rejection_and_expired_permits_never_write_files() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let sender = Fixture::new().await;
        let connected = connect(&sender.service, receiver.address.to_string())
            .await
            .unwrap();
        let service = sender.service.clone();
        let connection_id = connected.connection_id.clone();
        let task = tokio::spawn(async move {
            send(&service, connection_id, Some("reject me".into()), None).await
        });
        let id = receiver.decide(false).await;
        assert_eq!(task.await.unwrap().unwrap_err(), TRANSFER_REJECTED);
        assert!(!receiver
            .service
            .history_location
            .partial()
            .join(format!("{id}.part"))
            .exists());
        for (side, peer) in [(&receiver, &sender), (&sender, &receiver)] {
            let history = side
                .service
                .history
                .page(
                    &side.service.history_location,
                    &format!("device:{}", peer.service.id),
                    None,
                )
                .unwrap();
            assert_eq!(history.records[0].status, "rejected");
            if side.service.id == receiver.service.id {
                assert_eq!(history.records[0].id, id);
            }
        }
        let connection = sender
            .service
            .inner
            .lock()
            .unwrap()
            .connections
            .get(&connected.connection_id)
            .unwrap()
            .clone();
        let client = connection.client;
        let response = client
            .put(format!("{}/v1/upload/{}", connection.base, Uuid::new_v4()))
            .body("bad")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let id = Uuid::new_v4().to_string();
        receiver.service.inner.lock().unwrap().pending.insert(
            id.clone(),
            Pending {
                offer: Offer {
                    sender: "sender".into(),
                    sender_id: None,
                    kind: "file".into(),
                    name: "safe.txt".into(),
                    size: 3,
                },
                ip: "127.0.0.1".parse().unwrap(),
                expires: Instant::now() - Duration::from_secs(1),
                decision: None,
                token: Some("expired".into()),
            },
        );
        let response = client
            .put(format!("{}/v1/upload/{id}", connection.base))
            .bearer_auth("expired")
            .body("bad")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!receiver
            .service
            .history_location
            .partial()
            .join(format!("{id}.part"))
            .exists());
    });
}

#[test]
fn truncated_upload_is_cleaned_and_permit_is_single_use() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let sender = Fixture::new().await;
        let connected = connect(&sender.service, receiver.address.to_string())
            .await
            .unwrap();
        let connection = sender
            .service
            .inner
            .lock()
            .unwrap()
            .connections
            .get(&connected.connection_id)
            .unwrap()
            .clone();
        let offer = Offer {
            sender: "sender".into(),
            sender_id: None,
            kind: "file".into(),
            name: "safe.txt".into(),
            size: 10,
        };
        let cloned = connection.clone();
        let task = tokio::spawn(async move {
            small_json::<Permit>(
                cloned
                    .client
                    .post(format!("{}/v1/offers", cloned.base))
                    .json(&offer)
                    .send()
                    .await
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        let id = receiver.decide(true).await;
        let permit = task.await.unwrap();
        let response = connection
            .client
            .put(format!("{}/v1/upload/{id}", connection.base))
            .bearer_auth(&permit.token)
            .body("short")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            !receiver
                .service
                .history_location
                .partial()
                .join(format!("{id}.part"))
                .exists(),
            "temporary file must be removed"
        );
        let response = connection
            .client
            .put(format!("{}/v1/upload/{id}", connection.base))
            .bearer_auth(permit.token)
            .body("0123456789")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    });
}

#[test]
fn pinned_client_rejects_another_devices_certificate() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let other = Fixture::new().await;
        let client = client_builder()
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_der(&receiver.certificate).unwrap())
            .resolve("cliproam.local", other.address)
            .build()
            .unwrap();
        assert!(client
            .get(format!(
                "https://cliproam.local:{}/v1/info",
                other.address.port()
            ))
            .send()
            .await
            .is_err());
    });
}

#[test]
fn permits_require_the_approved_ip_and_token() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let receiver = Fixture::new().await;
        let sender = Fixture::new().await;
        let connected = connect(&sender.service, receiver.address.to_string())
            .await
            .unwrap();
        let connection = sender
            .service
            .inner
            .lock()
            .unwrap()
            .connections
            .get(&connected.connection_id)
            .unwrap()
            .clone();
        let id = Uuid::new_v4().to_string();
        let token = Uuid::new_v4().to_string();
        receiver.service.inner.lock().unwrap().pending.insert(
            id.clone(),
            Pending {
                offer: Offer {
                    sender: "sender".into(),
                    sender_id: None,
                    kind: "file".into(),
                    name: "safe.txt".into(),
                    size: 3,
                },
                ip: "192.168.1.123".parse().unwrap(),
                expires: Instant::now() + Duration::from_secs(60),
                decision: None,
                token: Some(token.clone()),
            },
        );
        let url = format!("{}/v1/upload/{id}", connection.base);
        let response = connection
            .client
            .put(&url)
            .bearer_auth(&token)
            .body("yes")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        receiver
            .service
            .inner
            .lock()
            .unwrap()
            .pending
            .get_mut(&id)
            .unwrap()
            .ip = "127.0.0.1".parse().unwrap();
        let response = connection
            .client
            .put(&url)
            .bearer_auth("wrong-token")
            .body("yes")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(receiver.service.inner.lock().unwrap().records.is_empty());
        let response = connection
            .client
            .put(&url)
            .bearer_auth(&token)
            .body("yes")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let history = receiver
            .service
            .history
            .page(&receiver.service.history_location, "legacy:sender", None)
            .unwrap();
        let record = history
            .records
            .iter()
            .find(|record| record.id == id)
            .unwrap();
        assert_eq!(
            tokio::fs::read(record.path.as_ref().unwrap())
                .await
                .unwrap(),
            b"yes"
        );
    });
}
