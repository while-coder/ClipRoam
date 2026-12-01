use super::{
    device_id, err, safe_name, AppHandle, LanState, Manager, Path, PathBuf, ReceivedPayload,
    Record, Service, TRANSFER_TTL,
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

// Grouped storage has independent offsets from the old per-transfer layout.
const INDEX: &str = "devices";
const DELETE_JOURNAL: &str = "delete-grouped";
const DELETE_LOG: &str = "delete-grouped.jsonl.tmp";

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

#[derive(Clone)]
pub(super) struct HistoryLocation {
    directory: PathBuf,
    owner: String,
}

impl HistoryLocation {
    pub(super) fn new(root: &Path, owner: &str) -> Result<Self, String> {
        Ok(Self {
            directory: root.join("history"),
            owner: device_id(owner).ok_or("本机设备 ID 不合法")?,
        })
    }

    fn metadata(&self) -> PathBuf {
        self.directory.join(".profiles").join(&self.owner)
    }

    pub(super) fn partial(&self) -> PathBuf {
        self.metadata().join(".partial")
    }

    fn device(&self, key: &str) -> Result<PathBuf, String> {
        let peer = if let Some(id) = key.strip_prefix("device:").and_then(device_id) {
            id
        } else if let Some(name) = key.strip_prefix("legacy:") {
            let digest = Sha256::digest(name.as_bytes());
            format!("legacy-{digest:x}")
        } else {
            return Err("设备记录 ID 无效".into());
        };
        Ok(self.directory.join(format!("{}_{peer}", self.owner)))
    }

    fn log(&self, key: &str) -> Result<PathBuf, String> {
        Ok(self.device(key)?.join("message.jsonl"))
    }

    fn attachments(&self, record: &Record) -> Result<PathBuf, String> {
        Ok(self.device(&record_device(record).key)?.join("files"))
    }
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

    fn index(&self, location: &HistoryLocation) -> Result<DeviceIndex, String> {
        let directory = location.metadata();
        let mut index = match fs::read(directory.join(format!("{INDEX}.json"))) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(err)?,
            Err(e) if e.kind() == ErrorKind::NotFound => DeviceIndex::new(),
            Err(e) => return Err(err(e)),
        };
        match fs::read(directory.join(format!("{DELETE_JOURNAL}.json"))) {
            Ok(bytes) => self.commit_delete(
                location,
                &mut index,
                serde_json::from_slice(&bytes).map_err(err)?,
            )?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(err(e)),
        }
        Ok(index)
    }

    fn delete(&self, location: &HistoryLocation, key: &str, id: &str) -> Result<(), String> {
        let _guard = self.transaction.lock().unwrap();
        let directory = location.metadata();
        let mut index = self.index(location)?;
        let entry = index.get(key).ok_or("消息不存在")?;
        let original = File::open(location.log(key)?).map_err(err)?;
        let temporary = directory.join(DELETE_LOG);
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
        atomic_json(&directory, DELETE_JOURNAL, &deletion)?;
        self.commit_delete(location, &mut index, deletion)
    }

    fn commit_delete(
        &self,
        location: &HistoryLocation,
        index: &mut DeviceIndex,
        deletion: Deletion,
    ) -> Result<(), String> {
        let directory = location.metadata();
        let journal = directory.join(format!("{DELETE_JOURNAL}.json"));
        let temporary = directory.join(DELETE_LOG);
        if temporary.try_exists().map_err(err)? {
            if let Err(e) = remove_message_content(location, deletion.message) {
                fs::remove_file(&journal).map_err(err)?;
                let _ = fs::remove_file(&temporary);
                return Err(e);
            }
            fs::rename(temporary, location.log(&deletion.key)?).map_err(err)?;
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

    fn devices(&self, location: &HistoryLocation) -> Result<Vec<HistoryDevice>, String> {
        let _guard = self.transaction.lock().unwrap();
        Ok(self
            .index(location)?
            .into_values()
            .map(|entry| entry.device)
            .collect())
    }

    pub(super) fn page(
        &self,
        location: &HistoryLocation,
        key: &str,
        cursor: Option<u64>,
    ) -> Result<HistoryPage, String> {
        let _guard = self.transaction.lock().unwrap();
        let index = self.index(location)?;
        let Some(entry) = index.get(key) else {
            return Ok(HistoryPage {
                records: vec![],
                next_cursor: None,
            });
        };
        let mut log = File::open(location.log(key)?).map_err(err)?;
        read_page(
            location,
            &mut log,
            cursor.unwrap_or(entry.end).min(entry.end),
        )
    }

    fn append(&self, location: &HistoryLocation, record: &Record) -> Result<(), String> {
        let _guard = self.transaction.lock().unwrap();
        self.append_locked(location, record)
    }

    fn append_locked(&self, location: &HistoryLocation, record: &Record) -> Result<(), String> {
        let directory = location.metadata();
        fs::create_dir_all(&directory).map_err(err)?;
        let mut index = self.index(location)?;
        let device = record_device(record);
        let key = device.key.clone();
        let log_path = location.log(&key)?;
        fs::create_dir_all(log_path.parent().ok_or("设备目录无效")?).map_err(err)?;
        let mut log = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(log_path)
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
        normalize_path(location, &mut stored, false);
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

    pub(super) fn text(
        &self,
        location: &HistoryLocation,
        key: &str,
        id: &str,
    ) -> Result<String, String> {
        let _guard = self.transaction.lock().unwrap();
        let index = self.index(location)?;
        let entry = index.get(key).ok_or("消息不存在")?;
        let mut log = File::open(location.log(key)?).map_err(err)?;
        let mut text = None;
        scan_from_end(&mut log, entry.end, |record| {
            if record.id == id && record.kind == "text" {
                text = record.text;
                true
            } else {
                false
            }
        })?;
        text.ok_or_else(|| "找不到消息正文".into())
    }

    fn mark_read(
        &self,
        location: &HistoryLocation,
        key: &str,
        latest_id: &str,
    ) -> Result<bool, String> {
        let _guard = self.transaction.lock().unwrap();
        let mut index = self.index(location)?;
        let Some(entry) = index.get_mut(key) else {
            return Ok(false);
        };
        if entry.device.latest_unread_id.as_deref() != Some(latest_id) {
            return Ok(false);
        }
        entry.device.unread = 0;
        entry.device.latest_unread_id = None;
        entry.read_through = Some(entry.end);
        self.save_index(&location.metadata(), &index)?;
        Ok(true)
    }
}

#[tauri::command]
pub(crate) async fn native_lan_history_devices(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
) -> Result<Vec<HistoryDevice>, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let location = HistoryLocation::new(&root, &device_id)?;
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.devices(&location))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_mark_read(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
    key: String,
    latest_id: String,
) -> Result<bool, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let location = HistoryLocation::new(&root, &device_id)?;
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.mark_read(&location, &key, &latest_id))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_page(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
    key: String,
    cursor: Option<u64>,
) -> Result<HistoryPage, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let location = HistoryLocation::new(&root, &device_id)?;
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.page(&location, &key, cursor))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_text(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
    key: String,
    id: String,
) -> Result<String, String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let location = HistoryLocation::new(&root, &device_id)?;
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.text(&location, &key, &id))
        .await
        .map_err(err)?
}

#[tauri::command]
pub(crate) async fn native_lan_history_delete(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
    key: String,
    id: String,
) -> Result<(), String> {
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let location = HistoryLocation::new(&root, &device_id)?;
    let history = state.history.clone();
    let record_id = id.clone();
    let location_owner = location.owner.clone();
    tokio::task::spawn_blocking(move || history.delete(&location, &key, &record_id))
        .await
        .map_err(err)??;
    if let Some(service) = state
        .service
        .lock()
        .await
        .as_ref()
        .filter(|service| service.id == location_owner)
    {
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

fn attachment_path(directory: &Path, name: &str) -> Result<PathBuf, String> {
    let path = directory.join(name);
    if !path.try_exists().map_err(err)? {
        return Ok(path);
    }
    let extension = Path::new(name)
        .extension()
        .and_then(|v| v.to_str())
        .filter(|extension| extension.len() < 220);
    let stem = if extension.is_some() {
        Path::new(name)
            .file_stem()
            .and_then(|v| v.to_str())
            .unwrap_or(name)
    } else {
        name
    };
    for index in 2..=u32::MAX {
        let suffix = match extension {
            Some(extension) => format!(" ({index}).{extension}"),
            None => format!(" ({index})"),
        };
        let max_stem = 240usize.saturating_sub(suffix.len());
        let mut end = max_stem.min(stem.len());
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        let path = directory.join(format!("{}{suffix}", &stem[..end]));
        if !path.try_exists().map_err(err)? {
            return Ok(path);
        }
    }
    Err("没有可用的附件文件名".into())
}

fn write_line(file: &mut File, record: &Record) -> Result<u64, String> {
    let mut line = serde_json::to_vec(record).map_err(err)?;
    line.push(b'\n');
    file.write_all(&line).map_err(err)?;
    Ok(line.len() as u64)
}

fn write_index(directory: &Path, index: &DeviceIndex) -> Result<(), String> {
    atomic_json(directory, INDEX, index)
}

fn atomic_json(directory: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    let temporary = directory.join(format!("{name}.tmp"));
    let mut file = File::create(&temporary).map_err(err)?;
    serde_json::to_writer(&mut file, value).map_err(err)?;
    file.sync_all().map_err(err)?;
    drop(file);
    fs::rename(temporary, directory.join(format!("{name}.json"))).map_err(err)
}

fn normalize_path(location: &HistoryLocation, record: &mut Record, absolute: bool) {
    let Some(path) = record.path.take() else {
        return;
    };
    match (record.direction.as_str(), record.kind.as_str()) {
        ("send", "file") if Path::new(&path).is_absolute() => record.path = Some(path),
        ("receive", "file") => {
            if let Some(name) = Path::new(&path).file_name().and_then(|name| name.to_str()) {
                if safe_name(name).is_ok() {
                    if let Ok(directory) = location.attachments(record) {
                        let path = if absolute {
                            directory.join(name)
                        } else {
                            Path::new("files").join(name)
                        };
                        record.path = Some(path.to_string_lossy().into_owned());
                    }
                }
            }
        }
        _ => {}
    }
}

fn remove_message_content(location: &HistoryLocation, mut message: Record) -> Result<(), String> {
    if message.direction != "receive" || message.kind != "file" {
        return Ok(());
    }
    normalize_path(location, &mut message, true);
    let Some(path) = message.path else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法清理附件：{e}")),
    }
}

fn preview(record: &mut Record) {
    if let Some(text) = record.text.as_mut() {
        if let Some((offset, _)) = text.char_indices().nth(2000) {
            text.truncate(offset);
        }
    }
}

fn scan_from_end(
    file: &mut File,
    mut position: u64,
    mut visit: impl FnMut(Record) -> bool,
) -> Result<Option<u64>, String> {
    let mut line = Vec::new();
    let mut block = [0; 16384];
    while position > 0 {
        let start = position.saturating_sub(block.len() as u64);
        let count = (position - start) as usize;
        file.seek(SeekFrom::Start(start)).map_err(err)?;
        file.read_exact(&mut block[..count]).map_err(err)?;
        for (index, &byte) in block[..count].iter().enumerate().rev() {
            if byte == b'\n' {
                if !line.is_empty() {
                    line.reverse();
                    if visit(serde_json::from_slice(&line).map_err(err)?) {
                        return Ok(Some(start + index as u64 + 1));
                    }
                    line.clear();
                }
            } else {
                line.push(byte);
            }
        }
        position = start;
    }
    if !line.is_empty() {
        line.reverse();
        visit(serde_json::from_slice(&line).map_err(err)?);
    }
    Ok(None)
}

fn read_page(
    location: &HistoryLocation,
    file: &mut File,
    position: u64,
) -> Result<HistoryPage, String> {
    let mut records = Vec::with_capacity(PAGE_SIZE);
    let next_cursor = scan_from_end(file, position, |mut record| {
        normalize_path(location, &mut record, true);
        preview(&mut record);
        records.push(record);
        records.len() == PAGE_SIZE
    })?;
    Ok(HistoryPage {
        records,
        next_cursor,
    })
}

pub(super) async fn commit_received(
    service: &Service,
    mut record: Record,
    payload: ReceivedPayload,
) -> Result<Record, String> {
    let store = service.history.clone();
    let location = service.history_location.clone();
    tokio::task::spawn_blocking(move || {
        match payload {
            ReceivedPayload::Text(text) => {
                record.text = Some(text);
                store.append(&location, &record)?;
            }
            ReceivedPayload::File(mut file) => {
                let _guard = store.transaction.lock().unwrap();
                let directory = location.attachments(&record)?;
                fs::create_dir_all(&directory).map_err(err)?;
                let destination = attachment_path(&directory, &record.name)?;
                fs::rename(&file.path, &destination).map_err(err)?;
                file.path = destination;
                record.path = Some(file.path.to_string_lossy().into_owned());
                store.append_locked(&location, &record)?;
                file.committed = true;
            }
        }
        preview(&mut record);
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
    let location = service.history_location.clone();
    record.path = path;
    let mut saved_record = record.clone();
    saved_record.text = text.map(str::to_owned);
    let result = tokio::task::spawn_blocking(move || -> Result<Record, String> {
        store.append(&location, &saved_record)?;
        preview(&mut saved_record);
        Ok(saved_record)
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

pub(super) async fn clean_partial_files(location: &HistoryLocation) -> Result<(), String> {
    let mut entries = match tokio::fs::read_dir(location.partial()).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(err(e)),
    };
    while let Some(entry) = entries.next_entry().await.map_err(err)? {
        if entry
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(device_id)
            .is_none()
        {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        // A previous service may still be finishing a transfer during a quick restart.
        if metadata.is_file()
            && metadata
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > TRANSFER_TTL)
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{PartialDirectory, Uuid};
    use super::*;

    #[test]
    fn pages_per_device_with_stable_cursors_and_ignores_old_receipts() {
        let root = std::env::temp_dir().join(format!("cliproam-history-{}", Uuid::new_v4()));
        let _cleanup = PartialDirectory {
            path: root.clone(),
            committed: false,
        };
        let store = HistoryStore::default();
        let owner = Uuid::new_v4().to_string();
        let location = HistoryLocation::new(&root, &owner).unwrap();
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
            text: Some("换行\n🙂".repeat(2000)),
            error: None,
        };
        let previous = root.join("history").join(&record.id);
        fs::create_dir_all(&previous).unwrap();
        fs::write(
            previous.join("receipt.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert!(store.devices(&location).unwrap().is_empty());
        assert!(store
            .page(&location, "legacy:旧设备", None)
            .unwrap()
            .records
            .is_empty());
        store.append(&location, &record).unwrap();
        assert_eq!(store.devices(&location).unwrap().len(), 1);
        let first_record = store.page(&location, &key, None).unwrap();
        assert!(first_record.records[0].path.is_none());
        assert_eq!(
            first_record.records[0]
                .text
                .as_ref()
                .unwrap()
                .chars()
                .count(),
            2000
        );
        assert_eq!(
            store.text(&location, &key, &record.id).unwrap(),
            *record.text.as_ref().unwrap()
        );
        assert!(legacy.join("receipt.json").exists());

        record.peer = "新名称".into();
        for timestamp in 3..=72 {
            record.id = Uuid::new_v4().to_string();
            record.created_at = timestamp;
            store.append(&location, &record).unwrap();
        }
        let log = root
            .join("history")
            .join(format!("{owner}_{peer}"))
            .join("message.jsonl");
        let mut file = OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"interrupted write").unwrap();
        drop(file);
        let first = store.page(&location, &key, None).unwrap();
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
        store.append(&location, &record).unwrap();
        let second = store.page(&location, &key, first.next_cursor).unwrap();
        assert_eq!(
            second
                .records
                .iter()
                .map(|record| record.created_at)
                .collect::<Vec<_>>(),
            (13..=42).rev().collect::<Vec<_>>()
        );
        let last = store.page(&location, &key, second.next_cursor).unwrap();
        assert_eq!(
            last.records
                .iter()
                .map(|record| record.created_at)
                .collect::<Vec<_>>(),
            (2..=12).rev().collect::<Vec<_>>()
        );
        assert!(last.next_cursor.is_none());
        assert_eq!(
            store.page(&location, &key, None).unwrap().records[0].created_at,
            73
        );
        let devices = store.devices(&location).unwrap();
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
        let owner = Uuid::new_v4().to_string();
        let location = HistoryLocation::new(&root, &owner).unwrap();
        let peer = Uuid::new_v4().to_string();
        let key = format!("device:{peer}");
        let deleted = Uuid::new_v4().to_string();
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
            path: None,
            text: Some("待删除".into()),
            error: None,
        };
        store.append(&location, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.text = Some("保留".into());
        store.append(&location, &record).unwrap();
        store.delete(&location, &key, &deleted).unwrap();
        assert!(store.text(&location, &key, &deleted).is_err());
        let records = store.page(&location, &key, None).unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, record.id);
        record.created_at = 2;
        record.id = Uuid::new_v4().to_string();
        store.append(&location, &record).unwrap();
        assert_eq!(store.page(&location, &key, None).unwrap().records.len(), 2);
    }

    #[test]
    fn deletes_received_file_and_preserves_other_files_and_local_profiles() {
        let root = std::env::temp_dir().join(format!("cliproam-delete-file-{}", Uuid::new_v4()));
        let _cleanup = PartialDirectory {
            path: root.clone(),
            committed: false,
        };
        let store = HistoryStore::default();
        let owner = Uuid::new_v4().to_string();
        let location = HistoryLocation::new(&root, &owner).unwrap();
        let peer_id = Uuid::new_v4().to_string();
        let key = format!("device:{peer_id}");
        let received_id = Uuid::new_v4().to_string();
        let name = "附件.txt";
        let files = root
            .join("history")
            .join(format!("{owner}_{peer_id}"))
            .join("files");
        let received = files.join(name);
        let original = root.join(name);
        fs::create_dir_all(&received).unwrap();
        fs::write(&original, b"original").unwrap();
        let mut record = Record {
            id: received_id.clone(),
            direction: "receive".into(),
            peer: "设备".into(),
            peer_id: Some(peer_id.clone()),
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
        store.append(&location, &record).unwrap();
        let other_owner = Uuid::new_v4().to_string();
        let other_location = HistoryLocation::new(&root, &other_owner).unwrap();
        let other_store = HistoryStore::default();
        let other_files = root
            .join("history")
            .join(format!("{other_owner}_{peer_id}"))
            .join("files");
        let other_attachment = other_files.join(name);
        fs::create_dir_all(&other_files).unwrap();
        fs::write(&other_attachment, b"other app instance").unwrap();
        let mut other_record = record.clone();
        other_record.id = Uuid::new_v4().to_string();
        other_record.path = Some(other_attachment.to_string_lossy().into_owned());
        other_store.append(&other_location, &other_record).unwrap();
        assert!(store.mark_read(&location, &key, &received_id).unwrap());
        assert_eq!(other_store.devices(&other_location).unwrap()[0].unread, 1);
        record.id = Uuid::new_v4().to_string();
        record.direction = "send".into();
        record.path = Some(original.to_string_lossy().into_owned());
        store.append(&location, &record).unwrap();

        // A failed cleanup must leave both records readable and allow a retry.
        assert!(store.delete(&location, &key, &received_id).is_err());
        assert_eq!(store.page(&location, &key, None).unwrap().records.len(), 2);
        fs::remove_dir(&received).unwrap();
        fs::write(&received, b"received").unwrap();
        let duplicate = attachment_path(&files, name).unwrap();
        assert_eq!(duplicate, files.join("附件 (2).txt"));
        fs::write(&duplicate, b"another attachment").unwrap();
        store.delete(&location, &key, &received_id).unwrap();
        assert!(!received.exists());
        assert_eq!(fs::read(&duplicate).unwrap(), b"another attachment");
        assert_eq!(
            store.page(&location, &key, None).unwrap().records[0].id,
            record.id
        );
        store.delete(&location, &key, &record.id).unwrap();
        assert!(store
            .page(&location, &key, None)
            .unwrap()
            .records
            .is_empty());
        let remaining = other_store
            .page(&other_location, &key, None)
            .unwrap()
            .records;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, other_record.id);
        assert_eq!(fs::read(other_attachment).unwrap(), b"other app instance");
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
        let owner = Uuid::new_v4().to_string();
        let location = HistoryLocation::new(&root, &owner).unwrap();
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
        store.append(&location, &record).unwrap();
        let original = record.id.clone();
        record.id = Uuid::new_v4().to_string();
        record.kind = "file".into();
        store.append(&location, &record).unwrap();
        assert_eq!(
            HistoryStore::default().devices(&location).unwrap()[0].unread,
            2
        );
        assert!(!store.mark_read(&location, &key, &original).unwrap());
        assert_eq!(store.devices(&location).unwrap()[0].unread, 2);
        assert!(store.mark_read(&location, &key, &record.id).unwrap());
        assert_eq!(store.devices(&location).unwrap()[0].unread, 0);

        record.id = Uuid::new_v4().to_string();
        let unread = record.id.clone();
        store.append(&location, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.status = "rejected".into();
        store.append(&location, &record).unwrap();
        record.id = Uuid::new_v4().to_string();
        record.status = "completed".into();
        record.direction = "send".into();
        store.append(&location, &record).unwrap();
        assert_eq!(store.devices(&location).unwrap()[0].unread, 1);
        store.delete(&location, &key, &original).unwrap();
        assert_eq!(store.devices(&location).unwrap()[0].unread, 1);
        store.delete(&location, &key, &unread).unwrap();
        assert_eq!(store.devices(&location).unwrap()[0].unread, 0);
    }
}
