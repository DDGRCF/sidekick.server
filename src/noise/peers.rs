//! 对端公钥固定（对照基线 `peers.go`）。
//!
//! `deviceID -> base64(pubkey)` 持久化为 0600 JSON；重连走 KK 握手时用它校验
//! 对端未被替换（pin mismatch）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::Value;

/// 固定公钥不匹配。
pub const ERR_PIN_MISMATCH: &str = "peer static key mismatch";
/// 对端未被固定。
pub const ERR_NOT_PINNED: &str = "peer not pinned";

/// 固定公钥存储。
#[derive(Debug, Default)]
pub struct PeerStore {
    path: Option<PathBuf>,
    peers: Mutex<BTreeMap<String, String>>,
}

impl PeerStore {
    /// 从磁盘加载（缺失或空文件即空存储）。
    ///
    /// # Errors
    /// 文件存在但不是合法 JSON 时返回错误。
    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        let mut store = Self::default();
        let Some(path) = path.filter(|path| !path.as_os_str().is_empty()) else {
            return Ok(store);
        };
        store.path = Some(path.to_path_buf());
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(error) => return Err(error.to_string()),
        };
        if raw.trim().is_empty() {
            return Ok(store);
        }
        let parsed: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let Value::Object(entries) = parsed else {
            return Err("peer store is not a JSON object".to_owned());
        };
        {
            let mut peers = match store.peers.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            for (device_id, value) in entries {
                if let Some(text) = value.as_str() {
                    peers.insert(device_id, text.to_owned());
                }
            }
        }
        Ok(store)
    }

    /// 读取固定公钥（32 字节）。
    pub fn get(&self, device_id: &str) -> Option<Vec<u8>> {
        let peers = lock(&self.peers);
        let encoded = peers.get(device_id)?;
        let raw = BASE64.decode(encoded).ok()?;
        if raw.len() != 32 {
            return None;
        }
        Some(raw)
    }

    /// 固定某设备的公钥并落盘（0600）。
    ///
    /// # Errors
    /// 公钥长度不为 32、或写盘失败时返回错误。
    pub fn pin(&self, device_id: &str, pubkey: &[u8]) -> Result<(), String> {
        if pubkey.len() != 32 {
            return Err("pubkey must be 32 bytes".to_owned());
        }
        if self.path.is_none() {
            return Err("peer store has no path to persist pins".to_owned());
        }
        let encoded = BASE64.encode(pubkey);
        let next = {
            let peers = lock(&self.peers);
            let mut next = peers.clone();
            next.insert(device_id.to_owned(), encoded);
            next
        };
        // 只有落盘成功才更新内存：否则会报告已配对，重启后却丢失固定公钥。
        self.persist_map(&next)?;
        *lock(&self.peers) = next;
        Ok(())
    }

    /// 校验对端静态公钥与固定值一致。
    ///
    /// # Errors
    /// 未固定或不匹配时返回错误文案。
    pub fn verify(&self, device_id: &str, remote_static: &[u8]) -> Result<(), String> {
        let pinned = self
            .get(device_id)
            .ok_or_else(|| ERR_NOT_PINNED.to_owned())?;
        if pinned.as_slice() != remote_static {
            return Err(ERR_PIN_MISMATCH.to_owned());
        }
        Ok(())
    }

    /// 全部固定项的副本。
    pub fn list(&self) -> BTreeMap<String, String> {
        lock(&self.peers).clone()
    }

    /// 落盘路径（测试/诊断用）。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn persist_map(&self, entries: &BTreeMap<String, String>) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Err("peer store has no path to persist pins".to_owned());
        };
        let entries = entries
            .iter()
            .map(|(device_id, encoded)| (device_id.clone(), Value::String(encoded.clone())))
            .collect::<serde_json::Map<String, Value>>();
        let mut body = serde_json::to_string_pretty(&Value::Object(entries))
            .map_err(|error| error.to_string())?;
        body.push('\n');
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        use std::io::Write;
        let mut file = std::fs::File::create(path).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| error.to_string())?;
        }
        file.write_all(body.as_bytes())
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
