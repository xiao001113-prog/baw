//! 会话持久化：`<data_dir>/sessions.enc`，AES-256-GCM，主密钥 `<data_dir>/master.key`（0600）。
//! 另外保存本地 WS 访问令牌 `<data_dir>/token`。

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSession {
    pub id: String,
    pub label: String,
    pub client_id: String,
    /// 只有登录完成后才写入；登录中的临时 id 不落盘（与原 CLI commitPendingSession 一致）。
    pub session_id: Option<String>,
    pub created_at: i64,
}

pub struct Store {
    dir: PathBuf,
    cipher: Aes256Gcm,
}

impl Store {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        set_mode(&dir, 0o700);
        let key = read_or_create(&dir.join("master.key"), || random_bytes::<32>().to_vec())?;
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| Error::Internal("bad master key".into()))?;
        Ok(Store { dir, cipher })
    }

    /// 本地 WS 访问令牌，首次启动生成后复用。
    pub fn access_token(&self) -> Result<String> {
        let t = read_or_create(&self.dir.join("token"), || hex::encode(random_bytes::<24>()).into_bytes())?;
        Ok(String::from_utf8_lossy(&t).trim().to_string())
    }

    pub fn load(&self) -> Result<Vec<StoredSession>> {
        let path = self.dir.join("sessions.enc");
        if !path.exists() {
            return Ok(vec![]);
        }
        let raw = B64
            .decode(fs::read(&path)?.trim_ascii())
            .map_err(|e| Error::Internal(format!("sessions.enc: {e}")))?;
        if raw.len() < 12 {
            return Err(Error::Internal("sessions.enc truncated".into()));
        }
        let (nonce, ct) = raw.split_at(12);
        let pt = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), ct)
            .map_err(|_| Error::Internal("sessions.enc decrypt failed".into()))?;
        serde_json::from_slice(&pt).map_err(|e| Error::Internal(format!("sessions.enc: {e}")))
    }

    pub fn save(&self, sessions: &[StoredSession]) -> Result<()> {
        let pt = serde_json::to_vec(sessions).map_err(|e| Error::Internal(e.to_string()))?;
        let nonce = random_bytes::<12>();
        let ct = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), pt.as_slice())
            .map_err(|_| Error::Internal("encrypt failed".into()))?;
        let mut raw = nonce.to_vec();
        raw.extend(ct);
        write_private(&self.dir.join("sessions.enc"), B64.encode(raw).as_bytes())
    }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("os rng");
    b
}

fn read_or_create(path: &Path, make: impl FnOnce() -> Vec<u8>) -> Result<Vec<u8>> {
    if path.exists() {
        return Ok(fs::read(path)?);
    }
    let v = make();
    write_private(path, &v)?;
    Ok(v)
}

/// 原子写（tmp + rename），权限 0600。
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        set_mode(&tmp, 0o600);
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("baw-rs-store-{}", uuid::Uuid::new_v4()));
        let s = Store::open(&dir).unwrap();
        let v = vec![StoredSession {
            id: "s1".into(),
            label: "a".into(),
            client_id: "c".into(),
            session_id: Some("x".into()),
            created_at: 1,
        }];
        s.save(&v).unwrap();
        let back = Store::open(&dir).unwrap().load().unwrap();
        assert_eq!(back[0].session_id.as_deref(), Some("x"));
        assert_eq!(s.access_token().unwrap(), Store::open(&dir).unwrap().access_token().unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
