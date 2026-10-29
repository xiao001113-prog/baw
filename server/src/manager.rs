//! 多会话管理：创建 / 删除 / 查找、启动时恢复、后台保活、合并写盘。

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

use tokio::sync::mpsc;

use crate::{
    error::{Error, Result},
    session::{Session, SessionInfo, Timing, now_ms},
    store::{Store, StoredSession},
    transport::Transport,
};

pub struct Manager {
    sessions: RwLock<HashMap<String, Arc<Session>>>,
    transport: Arc<Transport>,
    /// 会话变化后触发写盘（persist_loop 合并 50ms 内的请求）
    persist_tx: mpsc::UnboundedSender<()>,
    timing: Timing,
}

impl Manager {
    pub fn start(
        store: Arc<Store>,
        transport: Arc<Transport>,
        timing: Timing,
        keepalive: Duration,
    ) -> Result<Arc<Self>> {
        let (persist_tx, persist_rx) = mpsc::unbounded_channel();
        let mgr = Arc::new(Manager {
            sessions: RwLock::new(HashMap::new()),
            transport,
            persist_tx,
            timing,
        });

        for s in store.load()? {
            mgr.insert(s);
        }
        tokio::spawn(persist_loop(Arc::downgrade(&mgr), store, persist_rx));

        // 恢复的会话在后台逐个校验
        for s in mgr.all() {
            tokio::spawn(async move {
                if let Err(e) = s.refresh_status().await {
                    tracing::info!(session = %s.id, "restored session not usable: {e}");
                }
            });
        }
        tokio::spawn(keepalive_loop(Arc::downgrade(&mgr), keepalive));
        Ok(mgr)
    }

    fn insert(&self, stored: StoredSession) -> Arc<Session> {
        let s = Session::new(stored, self.transport.clone(), self.persist_tx.clone(), self.timing);
        self.sessions.write().unwrap().insert(s.id.clone(), s.clone());
        s
    }


    pub fn create(&self, label: Option<String>) -> SessionInfo {
        let id = format!("s_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let label = label.filter(|l| !l.trim().is_empty()).unwrap_or_else(|| id.clone());
        let s = self.insert(StoredSession {
            id,
            label,
            // 每个会话独立 clientId：后端以 clientId 区分 agent 实例
            client_id: uuid::Uuid::new_v4().to_string(),
            session_id: None,
            created_at: now_ms(),
        });
        let _ = self.persist_tx.send(());
        s.info()
    }

    pub async fn remove(&self, id: &str, logout: bool) -> Result<()> {
        let s = self.get(id)?;
        if logout {
            s.logout().await?;
        } else {
            s.cancel_login();
        }
        self.sessions.write().unwrap().remove(id);
        let _ = self.persist_tx.send(());
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Arc<Session>> {
        self.sessions
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| Error::SessionNotFound(id.to_string()))
    }

    pub fn all(&self) -> Vec<Arc<Session>> {
        let mut v: Vec<_> = self.sessions.read().unwrap().values().cloned().collect();
        v.sort_by_key(|s| s.stored().created_at);
        v
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        self.all().iter().map(|s| s.info()).collect()
    }
}

/// 合并短时间内的多次写盘请求。
async fn persist_loop(
    mgr: std::sync::Weak<Manager>,
    store: Arc<Store>,
    mut rx: mpsc::UnboundedReceiver<()>,
) {
    while rx.recv().await.is_some() {
        tokio::time::sleep(Duration::from_millis(50)).await;
        while rx.try_recv().is_ok() {}
        let Some(mgr) = mgr.upgrade() else { break };
        let snapshot: Vec<StoredSession> = mgr.all().iter().map(|s| s.stored()).collect();
        let store = store.clone();
        let r = tokio::task::spawn_blocking(move || store.save(&snapshot)).await;
        if let Ok(Err(e)) | Err(e) = r.map_err(|e| Error::Internal(e.to_string())) {
            tracing::error!("persist sessions failed: {e}");
        }
    }
}

async fn keepalive_loop(mgr: std::sync::Weak<Manager>, every: Duration) {
    let mut tick = tokio::time::interval(every);
    tick.tick().await;
    loop {
        tick.tick().await;
        let Some(m) = mgr.upgrade() else { break };
        for s in m.all().into_iter().filter(|s| s.is_active()) {
            tokio::spawn(async move {
                if let Err(e) = s.keepalive().await {
                    tracing::warn!(session = %s.id, "keepalive failed: {e}");
                }
            });
        }
    }
}
