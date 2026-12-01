use super::{
    device_id, err, safe_name, AppHandle, LanState, Manager, PartialDirectory, Path, PathBuf,
    Record, Service, Uuid, TRANSFER_TTL,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

const PAGE_SIZE: usize = 30;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistoryDevice {
    key: String,
    id: Option<String>,
    name: String,
    latest_at: u64,
    #[serde(default)]
    unread: u64,
    #[serde(default)]
    latest_unread_id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct IndexEntry {
    device: HistoryDevice,
    end: u64,
    #[serde(default)]
    read_through: Option<u64>,
}

type DeviceIndex = HashMap<String, IndexEntry>;

#[derive(Deserialize, Serialize)]
struct Deletion {
    key: String,
    entry: Option<IndexEntry>,
    message: Record,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistoryPage {
    pub(super) records: Vec<Record>,
    next_cursor: Option<u64>,
}

#[derive(Default)]
pub(super) struct HistoryStore {
    transaction: Mutex<()>,
    revision: AtomicU64,
}

impl HistoryStore {
    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn save_index(&self, directory: &Path, index: &DeviceIndex) -> Result<(), String> {
        write_index(directory, index)?;
        self.revision.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn index(&self, root: &Path) -> Result<DeviceIndex, String> {
        let directory = root.join("history");
        let mut index = match fs::read(directory.join("index.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(err)?,
            Err(e) if e.kind() == ErrorKind::NotFound => DeviceIndex::new(),
            Err(e) => return Err(err(e)),
        };
        match fs::read(directory.join("delete.json")) {
            Ok(bytes) => self.commit_delete(
                root,
                &mut index,
                serde_json::from_slice(&bytes).map_err(err)?,
            )?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(err(e)),
        }
        Ok(index)
    }

    fn delete(&self, root: &Path, key: &str, id: &str) -> Result<(), String> {
        let _guard = self.transaction.lock().unwrap();
        let directory = root.join("history");
        let mut index = self.index(root)?;
        let entry = index.get(key).ok_or("消息不存在")?;
        let original = File::open(log_path(&directory, key)?).map_err(err)?;
        let temporary = directory.join("delete.jsonl.tmp");
        let mut output = BufWriter::new(File::create(&temporary).map_err(err)?);
        let mut deleted = None;
        let mut end = 0;
        let mut original_end = 0;
        let cutoff = entry.read_through.unwrap_or(entry.end);
        let mut read_through = 0;
        let mut unread = 0;
        let mut latest_unread_id = None;
        let mut latest = None::<HistoryDevice>;
        let mut input = BufReader::new(original.take(entry.end));
        let mut row = Vec::new();
        while input.read_until(b'\n', &mut row).map_err(err)? > 0 {
            original_end += row.len() as u64;
            let record: Record = serde_json::from_slice(&row).map_err(err)?;
            if record.id == id {
                deleted = Some(record);
            } else {
                output.write_all(&row).map_err(err)?;
                end += row.len() as u64;
                if original_end <= cutoff {
                    read_through = end;
                } else if is_received_message(&record) {
                    unread += 1;
                    latest_unread_id = Some(record.id.clone());
                }
                if latest
                    .as_ref()
                    .is_none_or(|device| record.created_at >= device.latest_at)
                {
                    latest = Some(record_device(&record));
                }
            }
            row.clear();
        }
        let message = deleted.ok_or("消息不存在")?;
        output.flush().map_err(err)?;
        output.get_ref().sync_all().map_err(err)?;
        drop(output);
        drop(input);
        let deletion = Deletion {
            key: key.into(),
            entry: latest.map(|mut device| {
                device.unread = unread;
                device.latest_unread_id = latest_unread_id;
                IndexEntry {
                    device,
                    end,
                    read_through: Some(read_through),
                }
            }),
            message,
        };
        atomic_json(&directory, "delete", &deletion)?;
        self.commit_delete(root, &mut index, deletion)
    }

    fn commit_delete(
        &self,
        root: &Path,
        index: &mut DeviceIndex,
        deletion: Deletion,
    ) -> Result<(), String> {
        let directory = root.join("history");
        let journal = directory.join("delete.json");
        let temporary = directory.join("delete.jsonl.tmp");
        if temporary.try_exists().map_err(err)? {
            if let Err(e) = remove_message_content(root, deletion.message) {
                fs::remove_file(&journal).map_err(err)?;
                let _ = fs::remove_file(&temporary);
                return Err(e);
            }
            fs::rename(temporary, log_path(&directory, &deletion.key)?).map_err(err)?;
        }
        match deletion.entry {
            Some(entry) => {
                index.insert(deletion.key, entry);
            }
            None => {
                index.remove(&deletion.key);
            }
        }
        self.save_index(&directory, index)?;
        fs::remove_file(journal).map_err(err)
    }

    fn devices(&self, root: &Path) -> Result<Vec<HistoryDevice>, String> {
        let _guard = self.transaction.lock().unwrap();
        Ok(self
            .index(root)?
            .into_values()
            .map(|entry| entry.device)
            .collect())
    }

    pub(super) fn page(
        &self,
        root: &Path,
        key: &str,
        cursor: Option<u64>,
    ) -> Result<HistoryPage, String> {
        let _guard = self.transaction.lock().unwrap();
        let index = self.index(root)?;
        let Some(entry) = index.get(key) else {
            return Ok(HistoryPage {
                records: vec![],
                next_cursor: None,
            });
        };
        let mut log = File::open(log_path(&root.join("history"), key)?).map_err(err)?;
        read_page(root, &mut log, cursor.unwrap_or(entry.end).min(entry.end))
    }

    fn append(&self, root: &Path, record: &Record) -> Result<(), String> {
        let _guard = self.transaction.lock().unwrap();
        let directory = root.join("history");
        fs::create_dir_all(&directory).map_err(err)?;
        let mut index = self.index(root)?;
        let device = record_device(record);
        let key = device.key.clone();
        let mut log = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(log_path(&directory, &key)?)
            .map_err(err)?;
        let entry = index.entry(key).or_insert_with(|| IndexEntry {
            device: device.clone(),
            end: 0,
            read_through: None,
        });
        if log.metadata().map_err(err)?.len() < entry.end {
            return Err("会话记录文件不完整".into());
        }
        // The index commits the readable byte range. Discard an interrupted append before retrying.
        log.set_len(entry.end).map_err(err)?;
        log.seek(SeekFrom::Start(entry.end)).map_err(err)?;
        let mut stored = record.clone();
        normalize_path(root, &mut stored, false);
        entry.read_through.get_or_insert(entry.end);
        entry.end += write_line(&mut log, &stored)?;
        if device.latest_at >= entry.device.latest_at {
            entry.device.name = device.name;
            entry.device.latest_at = device.latest_at;
        }
        if is_received_message(record) {
            entry.device.unread += 1;
            entry.device.latest_unread_id = Some(record.id.clone());
        }
        log.sync_data().map_err(err)?;
        self.save_index(&directory, &index)
    }

    fn mark_read(&self, root: &Path, key: &str, latest_id: &str) -> Result<bool, String> {
        let _guard = self.transaction.lock().unwrap();
        let mut index = self.index(root)?;
        let Some(entry) = index.get_mut(key) else {
            return Ok(false);
        };
        if entry.device.latest_unread_id.as_deref() != Some(latest_id) {
            return Ok(false);
        }
        entry.device.unread = 0;
        entry.device.latest_unread_id = None;
        entry.read_through = Some(entry.end);
        self.save_index(&root.join("history"), &index)?;
        Ok(true)
    }
}

#[tauri::command]
pub(crate) async fn native_lan_history_devices(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
) -> Result<Vec<HistoryDevice>, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.devices(&root))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_mark_read(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    key: String,
    latest_id: String,
) -> Result<bool, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.mark_read(&root, &key, &latest_id))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_page(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    key: String,
    cursor: Option<u64>,
) -> Result<HistoryPage, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.page(&root, &key, cursor))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_delete(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    key: String,
    id: String,
) -> Result<(), String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let history = state.history.clone();
    let record_id = id.clone();
    tokio::task::spawn_blocking(move || history.delete(&root, &key, &record_id))
        .await
        .map_err(err)??;
    if let Some(service) = state.service.lock().await.as_ref() {
        service
            .inner
            .lock()
            .unwrap()
            .records
            .retain(|record| record.id != id);
    }
    Ok(())
}

fn record_device(record: &Record) -> HistoryDevice {
    let id = record.peer_id.as_deref().and_then(device_id);
    let key = match &id {
        Some(id) => format!("device:{id}"),
        None => format!("legacy:{}", record.peer),
    };
    HistoryDevice {
        key,
        id,
        name: record.peer.clone(),
        latest_at: record.created_at,
        unread: 0,
        latest_unread_id: None,
    }
}

fn is_received_message(record: &Record) -> bool {
    record.direction == "receive" && record.status == "completed"
}

fn log_path(directory: &Path, key: &str) -> Result<PathBuf, String> {
    if let Some(id) = key.strip_prefix("device:").and_then(device_id) {
        return Ok(directory.join(format!("{id}.jsonl")));
    }
    if let Some(name) = key.strip_prefix("legacy:") {
        let digest = Sha256::digest(name.as_bytes());
        return Ok(directory.join(format!("legacy-{digest:x}.jsonl")));
    }
    Err("设备记录 ID 无效".into())
}

fn write_line(file: &mut File, record: &Record) -> Result<u64, String> {
    let mut line = serde_json::to_vec(record).map_err(err)?;
    line.push(b'\n');
    file.write_all(&line).map_err(err)?;
    Ok(line.len() as u64)
}

fn write_index(directory: &Path, index: &DeviceIndex) -> Result<(), String> {
    atomic_json(directory, "index", index)
}

fn atomic_json(directory: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    let temporary = directory.join(format!("{name}.tmp"));
    let mut file = File::create(&temporary).map_err(err)?;
    serde_json::to_writer(&mut file, value).map_err(err)?;
    file.sync_all().map_err(err)?;
    drop(file);
    fs::rename(temporary, directory.join(format!("{name}.json"))).map_err(err)
}

fn normalize_path(root: &Path, record: &mut Record, absolute: bool) {
    if record.path.is_none() || Uuid::parse_str(&record.id).is_err() {
        record.path = None;
        return;
    }
    let path = match (record.direction.as_str(), record.kind.as_str()) {
        ("receive", _) if safe_name(&record.name).is_ok() => PathBuf::from("inbox")
            .join(&record.id)
            .join("files")
            .join(&record.name),
        ("send", "file")
            if record
                .path
                .as_deref()
                .is_some_and(|path| Path::new(path).is_absolute()) =>
        {
            return
        }
        ("send", "text") => PathBuf::from("history")
            .join(&record.id)
            .join("message.txt"),
        _ => {
            record.path = None;
            return;
        }
    };
    record.path = Some(
        if absolute { root.join(path) } else { path }
            .to_string_lossy()
            .into_owned(),
    );
}

fn remove_message_content(root: &Path, mut message: Record) -> Result<(), String> {
    // Outgoing file records reference the original, not a copy owned by ClipRoam.
    if message.direction == "send" && message.kind == "file" {
        return Ok(());
    }
    normalize_path(root, &mut message, true);
    let Some(path) = message.path else {
        return Ok(());
    };
    let path = Path::new(&path);
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("无法清理消息内容：{e}")),
    }
    if let Some(directory) = path.parent() {
        let _ = fs::remove_dir(directory);
        if message.direction == "receive" {
            let _ = fs::remove_dir(root.join("inbox").join(message.id));
        }
    }
    Ok(())
}

fn read_page(root: &Path, file: &mut File, mut position: u64) -> Result<HistoryPage, String> {
    let mut records = Vec::with_capacity(PAGE_SIZE);
    let mut suffix = Vec::new();
    // Read backward in blocks and retain only the fragment crossing a block boundary.
    while position > 0 {
        let start = position.saturating_sub(8192);
        let size = (position - start) as usize;
        let mut block = vec![0; size];
        file.seek(SeekFrom::Start(start)).map_err(err)?;
        file.read_exact(&mut block).map_err(err)?;
        block.append(&mut suffix);
        let mut end = block.len();
        for i in (0..size).rev().filter(|&i| block[i] == b'\n') {
            if i + 1 < end {
                let mut record = serde_json::from_slice(&block[i + 1..end]).map_err(err)?;
                normalize_path(root, &mut record, true);
                records.push(record);
                if records.len() == PAGE_SIZE {
                    return Ok(HistoryPage {
                        records,
                        next_cursor: Some(start + i as u64 + 1),
                    });
                }
            }
            end = i;
        }
        block.truncate(end);
        suffix = block;
        position = start;
    }
    if !suffix.is_empty() {
        let mut record = serde_json::from_slice(&suffix).map_err(err)?;
        normalize_path(root, &mut record, true);
        records.push(record);
    }
    Ok(HistoryPage {
        records,
        next_cursor: None,
    })
}

pub(super) async fn commit_received(
    service: &Service,
    record: Record,
    mut cleanup: PartialDirectory,
) -> Result<Record, String> {
    let store = service.history.clone();
    let root = service.root.clone();
    tokio::task::spawn_blocking(move || {
        let destination = root.join("inbox").join(&record.id);
        fs::rename(&cleanup.path, &destination).map_err(err)?;
        cleanup.path = destination;
        store.append(&root, &record)?;
        cleanup.committed = true;
        drop(cleanup);
        Ok(record)
    })
    .await
    .map_err(err)?
}

pub(super) async fn finish(
    service: &Service,
    id: &str,
    text: Option<&str>,
    path: Option<String>,
    failure: Option<String>,
) {
    let Some(mut record) = service.final_record(id, failure) else {
        return;
    };
    let store = service.history.clone();
    let root = service.root.clone();
    record.path = path;
    let saved_record = record.clone();
    let text = text.map(str::to_owned);
    let result = tokio::task::spawn_blocking(move || -> Result<Record, String> {
        let mut record = saved_record;
        if let Some(text) = text {
            let directory = root.join("history").join(&record.id);
            fs::create_dir_all(&directory).map_err(err)?;
            let mut cleanup = PartialDirectory {
                path: directory.clone(),
                committed: false,
            };
            let path = directory.join("message.txt");
            let mut file = File::create(&path).map_err(err)?;
            file.write_all(text.as_bytes()).map_err(err)?;
            file.sync_data().map_err(err)?;
            record.path = Some(path.to_string_lossy().into_owned());
            store.append(&root, &record)?;
            cleanup.committed = true;
        } else {
            store.append(&root, &record)?;
        }
        Ok(record)
    })
    .await
    .map_err(err)
    .and_then(|result| result);
    match result {
        Ok(record) => service.publish_record(record),
        Err(e) => {
            log::warn!("[lan] could not save transfer history: {e}");
            let mut record = record;
            record.error = Some(match record.error {
                Some(error) => format!("{error}。记录保存失败：{e}"),
                None => format!("记录保存失败：{e}"),
            });
            service.publish_record(record);
        }
    }
}

pub(super) async fn clean_inbox(root: &Path) -> Result<(), String> {
    let mut entries = match tokio::fs::read_dir(root.join("inbox/.partial")).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(err(e)),
    };
    while let Some(entry) = entries.next_entry().await.map_err(err)? {
        if Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err() {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        // A previous service may still be finishing a transfer during a quick restart.
        if metadata.is_dir()
            && metadata
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > TRANSFER_TTL)
        {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_per_device_with_stable_cursors_and_ignores_old_receipts() {
        let root = std::env::temp_dir().join(format!("cliproam-history-{}", Uuid::new_v4()));
        let _cleanup = PartialDirectory {
            path: root.clone(),
            committed: false,
        };
        let store = HistoryStore::default();
        let id = Uuid::new_v4().to_string();
        let legacy = root.join("inbox").join(&id);
        fs::create_dir_all(&legacy).unwrap();
        let receipt = serde_json::json!({
            "id": id, "direction": "receive", "peer": "旧设备", "kind": "text",
            "name": "文本.txt", "size": 3, "transferred": 3, "status": "completed",
            "createdAt": 1, "path": "/old/app/container", "text": "旧"
        });
        fs::write(
            legacy.join("receipt.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let peer = Uuid::new_v4().to_string();
        let key = format!("device:{peer}");
        let mut record = Record {
            id: Uuid::new_v4().to_string(),
            direction: "send".into(),
            peer: "旧名称".into(),
            peer_id: Some(peer.clone()),
            kind: "text".into(),
            name: "文本.txt".into(),
            size: 1,
            transferred: 1,
            status: "completed".into(),
            created_at: 2,
            path: Some("/old/path".into()),
            text: Some("换行\n🙂".repeat(330)),
            error: None,
        };
        let previous = root.join("history").join(&record.id);
        fs::create_dir_all(&previous).unwrap();
        fs::write(
            previous.join("receipt.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert!(store.devices(&root).unwrap().is_empty());
        assert!(store
            .page(&root, "legacy:旧设备", None)
            .unwrap()
            .records
            .is_empty());
        store.append(&root, &record).unwrap();
        assert_eq!(store.devices(&root).unwrap().len(), 1);
        let first_record = store.page(&root, &key, None).unwrap();
        assert_eq!(
            Path::new(first_record.records[0].path.as_deref().unwrap()),
            previous.join("message.txt")
        );
        assert!(legacy.join("receipt.json").exists());

        record.peer = "新名称".into();
        for timestamp in 3..=72 {
            record.id = Uuid::new_v4().to_string();
            record.created_at = timestamp;
            store.append(&root, &record).unwrap();
        }
        let log = root.join("history").join(format!("{peer}.jsonl"));
        let mut file = OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"interrupted write").unwrap();
        drop(file);
        let first = store.page(&root, &key, None).unwrap();
        assert_eq!(
            first
                .records
                .iter()
                .map(|record| record.created_at)
                .collect::<Vec<_>>(),
            (43..=72).rev().collect::<Vec<_>>()
        );

        record.id = Uuid::new_v4().to_string();
        record.created_at = 73;
        store.append(&root, &record).unwrap();
        let second = store.page(&root, &key, first.next_cursor).unwrap();
        assert_eq!(
            second
                .records
                .iter()
                .map(|record| record.created_at)
                .collect::<Vec<_>>(),
            (13..=42).rev().collect::<Vec<_>>()
        );
        let last = store.page(&root, &key, second.next_cursor).unwrap();
        assert_eq!(
            last.records
                .iter()
                .map(|record| record.created_at)
                .collect::<Vec<_>>(),
            (2..=12).rev().collect::<Vec<_>>()
        );
        assert!(last.next_cursor.is_none());
        assert_eq!(
            store.page(&root, &key, None).unwrap().records[0].created_at,
            73
        );
        let devices = store.devices(&root).unwrap();
        assert_eq!(
            devices
                .iter()
                .find(|device| device.id.as_deref() == Some(&peer))
                .unwrap()
                .name,
            "新名称"
        );
        assert!(!fs::read_to_string(log)
            .unwrap()
            .contains("interrupted write"));
    }
    #[test]
    fn deletes_one_message_and_body_without_affecting_others() {
        let root = std::env::temp_dir().join(format!("cliproam-delete-{}", Uuid::new_v4()));
        let _cleanup = PartialDirectory {
            path: root.clone(),
            committed: false,
        };
        let store = HistoryStore::default();
        let peer = Uuid::new_v4().to_string();
        let key = format!("device:{peer}");
        let deleted = Uuid::new_v4().to_string();
        let body = root.join("history").join(&deleted).join("message.txt");
        fs::create_dir_all(body.parent().unwrap()).unwrap();
        fs::write(&body, "待删除").unwrap();
        let mut record = Record {
            id: deleted.clone(),
            direction: "send".into(),
            peer: "设备".into(),
            peer_id: Some(peer),
            kind: "text".into(),
            name: "文本.txt".into(),
            size: 9,
            transferred: 9,
            status: "completed".into(),
            created_at: 1,
            path: Some(body.to_string_lossy().into_owned()),
            text: Some("待删除".into()),
            error: None,
        };
        store.append(&root, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.path = None;
        record.text = Some("保留".into());
        store.append(&root, &record).unwrap();
        store.delete(&root, &key, &deleted).unwrap();
        assert!(!body.exists());
        let records = store.page(&root, &key, None).unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, record.id);
        record.created_at = 2;
        record.id = Uuid::new_v4().to_string();
        store.append(&root, &record).unwrap();
        assert_eq!(store.page(&root, &key, None).unwrap().records.len(), 2);
    }

    #[test]
    fn deletes_received_file_and_preserves_outgoing_original() {
        let root = std::env::temp_dir().join(format!("cliproam-delete-file-{}", Uuid::new_v4()));
        let _cleanup = PartialDirectory {
            path: root.clone(),
            committed: false,
        };
        let store = HistoryStore::default();
        let peer_id = Uuid::new_v4().to_string();
        let key = format!("device:{peer_id}");
        let received_id = Uuid::new_v4().to_string();
        let name = "附件.txt";
        let inbox = root.join("inbox").join(&received_id);
        let received = inbox.join("files").join(name);
        let original = root.join(name);
        fs::create_dir_all(&received).unwrap();
        fs::write(&original, b"original").unwrap();
        let mut record = Record {
            id: received_id.clone(),
            direction: "receive".into(),
            peer: "设备".into(),
            peer_id: Some(peer_id),
            kind: "file".into(),
            name: name.into(),
            size: 8,
            transferred: 8,
            status: "completed".into(),
            created_at: 1,
            path: Some(received.to_string_lossy().into_owned()),
            text: None,
            error: None,
        };
        store.append(&root, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.direction = "send".into();
        record.path = Some(original.to_string_lossy().into_owned());
        store.append(&root, &record).unwrap();

        // A failed cleanup must leave both records readable and allow a retry.
        assert!(store.delete(&root, &key, &received_id).is_err());
        assert_eq!(store.page(&root, &key, None).unwrap().records.len(), 2);
        fs::remove_dir(&received).unwrap();
        fs::write(&received, b"received").unwrap();
        store.delete(&root, &key, &received_id).unwrap();
        assert!(!inbox.exists());
        assert_eq!(
            store.page(&root, &key, None).unwrap().records[0].id,
            record.id
        );
        store.delete(&root, &key, &record.id).unwrap();
        assert!(store.page(&root, &key, None).unwrap().records.is_empty());
        assert_eq!(fs::read(&original).unwrap(), b"original");
    }

    #[test]
    fn counts_unread_receipts_and_preserves_arrivals_during_mark_read() {
        let root = std::env::temp_dir().join(format!("cliproam-unread-{}", Uuid::new_v4()));
        let _cleanup = PartialDirectory {
            path: root.clone(),
            committed: false,
        };
        let store = HistoryStore::default();
        let peer_id = Uuid::new_v4().to_string();
        let key = format!("device:{peer_id}");
        let mut record = Record {
            id: Uuid::new_v4().to_string(),
            direction: "receive".into(),
            peer: "对端".into(),
            peer_id: Some(peer_id),
            kind: "text".into(),
            name: "文本.txt".into(),
            size: 0,
            transferred: 0,
            status: "completed".into(),
            created_at: 1,
            path: None,
            text: None,
            error: None,
        };
        store.append(&root, &record).unwrap();
        let original = record.id.clone();
        record.id = Uuid::new_v4().to_string();
        record.kind = "file".into();
        store.append(&root, &record).unwrap();
        assert_eq!(HistoryStore::default().devices(&root).unwrap()[0].unread, 2);
        assert!(!store.mark_read(&root, &key, &original).unwrap());
        assert_eq!(store.devices(&root).unwrap()[0].unread, 2);
        assert!(store.mark_read(&root, &key, &record.id).unwrap());
        assert_eq!(store.devices(&root).unwrap()[0].unread, 0);

        record.id = Uuid::new_v4().to_string();
        let unread = record.id.clone();
        store.append(&root, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.status = "rejected".into();
        store.append(&root, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.status = "completed".into();
        record.direction = "send".into();
        store.append(&root, &record).unwrap();
        assert_eq!(store.devices(&root).unwrap()[0].unread, 1);
        store.delete(&root, &key, &original).unwrap();
        assert_eq!(store.devices(&root).unwrap()[0].unread, 1);
        store.delete(&root, &key, &unread).unwrap();
        assert_eq!(store.devices(&root).unwrap()[0].unread, 0);
    }
}
