//! 跨平台视频下载管理器：支持并发任务队列、HLS AES-128 分片并发下载、
//! 真断点续传（重启保留已下分片）、链接过期自动刷新、纯 Rust 无损封装 MP4。

use crate::api::Api;
use crate::net::{edge, fetch_bytes_long as fetch_bytes};
use crate::ts2mp4;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Semaphore;

const SEG_CONCURRENCY: usize = 6;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Muxing,
    Paused,
    Done,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadTask {
    pub id: String,
    pub kind: String,
    pub video_id: i64,
    pub ep: u32,
    pub title: String,
    pub ep_title: String,
    pub cover: String,
    #[serde(default)]
    pub source_url: String,
    pub status: DownloadStatus,
    pub progress: f32,
    pub done_segs: u32,
    pub total_segs: u32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    #[serde(default)]
    pub file_path: String,
    #[serde(default)]
    pub exported_path: String,
    #[serde(default)]
    pub exported_uri: String,
    #[serde(default)]
    pub error: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadConfig {
    pub save_dir: String,
    pub max_concurrent: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EnqueueItem {
    #[serde(default)]
    pub kind: String,
    pub video_id: i64,
    #[serde(default = "default_ep")]
    pub ep: u32,
    pub title: String,
    #[serde(default)]
    pub ep_title: String,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub source_url: String,
}

fn default_ep() -> u32 {
    1
}

struct Inner {
    app: Option<AppHandle>,
    data_dir: PathBuf,
    tasks: Vec<DownloadTask>,
    config: DownloadConfig,
    flags: HashMap<String, Arc<AtomicBool>>,
    running: usize,
}

#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Mutex<Inner>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_save_dir(app: &AppHandle, data_dir: &Path) -> PathBuf {
    #[cfg(target_os = "android")]
    {
        let _ = app;
        return data_dir.join("downloads");
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(custom) = std::env::var("HGHUB_DOWNLOAD_DIR") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        let preferred = PathBuf::from(r"E:\AI视频成品");
        if preferred.exists() {
            return preferred.join("HGhub");
        }
        if let Ok(dl) = app.path().download_dir() {
            return dl.join("HGhub");
        }
        return data_dir.join("downloads");
    }

    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    {
        if let Ok(dl) = app.path().download_dir() {
            return dl.join("HGhub");
        }
        data_dir.join("downloads")
    }
}

fn sanitize_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        let bad = matches!(
            ch,
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'..='\x1F'
        );
        if bad {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.').to_string();
    let limited: String = trimmed.chars().take(84).collect();
    if limited.is_empty() {
        "video".to_string()
    } else {
        limited
    }
}

fn make_task_id(kind: &str, video_id: i64, ep: u32) -> String {
    if kind == "post" {
        format!("post_{video_id}")
    } else {
        format!("video_{video_id}_ep{ep}")
    }
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                app: None,
                data_dir: PathBuf::new(),
                tasks: Vec::new(),
                config: DownloadConfig {
                    save_dir: String::new(),
                    max_concurrent: 2,
                },
                flags: HashMap::new(),
                running: 0,
            })),
        }
    }

    pub fn bind(&self, app: AppHandle, data_dir: PathBuf) {
        let def_dir = default_save_dir(&app, &data_dir);
        let cfg_path = data_dir.join("download_config.json");
        let list_path = data_dir.join("downloads.json");

        let mut cfg = DownloadConfig {
            save_dir: def_dir.to_string_lossy().to_string(),
            max_concurrent: 2,
        };
        if let Ok(text) = std::fs::read_to_string(&cfg_path) {
            if let Ok(saved) = serde_json::from_str::<DownloadConfig>(&text) {
                if !saved.save_dir.trim().is_empty() {
                    cfg.save_dir = saved.save_dir;
                }
                cfg.max_concurrent = saved.max_concurrent.clamp(1, 4);
            }
        }
        let _ = std::fs::create_dir_all(&cfg.save_dir);
        let _ = std::fs::create_dir_all(data_dir.join("downloads_cache"));

        let mut tasks: Vec<DownloadTask> = std::fs::read_to_string(&list_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();

        // 上次未完成的任务重启后变为「已暂停」，保留分片缓存以支持断点续传
        for t in &mut tasks {
            if matches!(
                t.status,
                DownloadStatus::Queued | DownloadStatus::Downloading | DownloadStatus::Muxing
            ) {
                t.status = DownloadStatus::Paused;
                t.speed_bps = 0;
            }
        }

        let mut g = self.inner.lock().unwrap();
        g.app = Some(app);
        g.data_dir = data_dir;
        g.config = cfg;
        g.tasks = tasks;
        drop(g);
        self.persist_tasks();
        self.persist_config();
    }

    fn persist_tasks(&self) {
        let (path, tasks) = {
            let g = self.inner.lock().unwrap();
            if g.data_dir.as_os_str().is_empty() {
                return;
            }
            (g.data_dir.join("downloads.json"), g.tasks.clone())
        };
        if let Ok(text) = serde_json::to_string_pretty(&tasks) {
            let _ = std::fs::write(path, text);
        }
    }

    fn persist_config(&self) {
        let (path, cfg) = {
            let g = self.inner.lock().unwrap();
            if g.data_dir.as_os_str().is_empty() {
                return;
            }
            (g.data_dir.join("download_config.json"), g.config.clone())
        };
        if let Ok(text) = serde_json::to_string_pretty(&cfg) {
            let _ = std::fs::write(path, text);
        }
    }

    fn emit_list(&self) {
        let (app, tasks) = {
            let g = self.inner.lock().unwrap();
            (g.app.clone(), g.tasks.clone())
        };
        if let Some(a) = app {
            let _ = a.emit("dl:list", &tasks);
        }
    }

    fn emit_one(&self, task: &DownloadTask) {
        let app = self.inner.lock().unwrap().app.clone();
        if let Some(a) = app {
            let _ = a.emit("dl:update", task);
        }
    }

    pub fn list(&self) -> Vec<DownloadTask> {
        self.inner.lock().unwrap().tasks.clone()
    }

    pub fn file_path_for(&self, id: &str) -> Option<PathBuf> {
        let g = self.inner.lock().unwrap();
        g.tasks
            .iter()
            .find(|t| t.id == id && !t.file_path.is_empty())
            .map(|t| PathBuf::from(&t.file_path))
    }

    pub fn config(&self) -> DownloadConfig {
        self.inner.lock().unwrap().config.clone()
    }

    pub fn set_config(&self, save_dir: Option<String>, max_concurrent: Option<u32>) -> Result<DownloadConfig, String> {
        let cfg = {
            let mut g = self.inner.lock().unwrap();
            if let Some(dir) = save_dir {
                let trimmed = dir.trim();
                if !trimmed.is_empty() {
                    let p = PathBuf::from(trimmed);
                    std::fs::create_dir_all(&p)
                        .map_err(|e| format!("无法创建下载目录 {}: {e}", p.display()))?;
                    g.config.save_dir = p.to_string_lossy().to_string();
                }
            }
            if let Some(mc) = max_concurrent {
                g.config.max_concurrent = mc.clamp(1, 4);
            }
            g.config.clone()
        };
        self.persist_config();
        self.pump();
        Ok(cfg)
    }

    pub fn enqueue(&self, items: Vec<EnqueueItem>) -> Vec<DownloadTask> {
        let now = now_ms();
        let mut touched = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            for item in items {
                let kind = if item.kind == "post" { "post" } else { "video" };
                let ep = if kind == "post" { 1 } else { item.ep.max(1) };
                let id = make_task_id(kind, item.video_id, ep);
                if let Some(existing) = g.tasks.iter_mut().find(|t| t.id == id) {
                    if !item.source_url.is_empty() {
                        existing.source_url = item.source_url;
                    }
                    if matches!(existing.status, DownloadStatus::Paused | DownloadStatus::Error) {
                        existing.status = DownloadStatus::Queued;
                        existing.error.clear();
                        existing.updated_at = now;
                    } else if existing.status == DownloadStatus::Done
                        && !existing.file_path.is_empty()
                        && !Path::new(&existing.file_path).exists()
                    {
                        // 本地文件已被手动删掉，重新排队下载
                        existing.status = DownloadStatus::Queued;
                        existing.progress = 0.0;
                        existing.done_segs = 0;
                        existing.downloaded_bytes = 0;
                        existing.error.clear();
                        existing.updated_at = now;
                    }
                    touched.push(existing.clone());
                } else {
                    let ep_title = if !item.ep_title.trim().is_empty() {
                        item.ep_title.trim().to_string()
                    } else if kind == "post" {
                        "视频".to_string()
                    } else {
                        format!("第 {ep} 集")
                    };
                    let task = DownloadTask {
                        id,
                        kind: kind.to_string(),
                        video_id: item.video_id,
                        ep,
                        title: item.title.trim().to_string(),
                        ep_title,
                        cover: item.cover,
                        source_url: item.source_url,
                        status: DownloadStatus::Queued,
                        progress: 0.0,
                        done_segs: 0,
                        total_segs: 0,
                        downloaded_bytes: 0,
                        total_bytes: 0,
                        speed_bps: 0,
                        file_path: String::new(),
                        exported_path: String::new(),
                        exported_uri: String::new(),
                        error: String::new(),
                        created_at: now,
                        updated_at: now,
                    };
                    touched.push(task.clone());
                    g.tasks.insert(0, task);
                }
            }
        }
        self.persist_tasks();
        self.emit_list();
        self.pump();
        touched
    }

    pub fn pause(&self, id: &str) {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(flag) = g.flags.get(id) {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                if matches!(t.status, DownloadStatus::Queued | DownloadStatus::Downloading) {
                    t.status = DownloadStatus::Paused;
                    t.speed_bps = 0;
                    t.updated_at = now_ms();
                }
            }
        }
        self.persist_tasks();
        self.emit_list();
    }

    pub fn resume(&self, id: &str) {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                if matches!(t.status, DownloadStatus::Paused | DownloadStatus::Error) {
                    t.status = DownloadStatus::Queued;
                    t.error.clear();
                    t.updated_at = now_ms();
                }
            }
        }
        self.persist_tasks();
        self.emit_list();
        self.pump();
    }

    pub fn pause_all(&self) {
        {
            let mut g = self.inner.lock().unwrap();
            for flag in g.flags.values() {
                flag.store(true, Ordering::SeqCst);
            }
            let now = now_ms();
            for t in &mut g.tasks {
                if matches!(t.status, DownloadStatus::Queued | DownloadStatus::Downloading) {
                    t.status = DownloadStatus::Paused;
                    t.speed_bps = 0;
                    t.updated_at = now;
                }
            }
        }
        self.persist_tasks();
        self.emit_list();
    }

    pub fn resume_all(&self) {
        {
            let mut g = self.inner.lock().unwrap();
            let now = now_ms();
            for t in &mut g.tasks {
                if matches!(t.status, DownloadStatus::Paused | DownloadStatus::Error) {
                    t.status = DownloadStatus::Queued;
                    t.error.clear();
                    t.updated_at = now;
                }
            }
        }
        self.persist_tasks();
        self.emit_list();
        self.pump();
    }

    pub fn remove(&self, id: &str, delete_file: bool) {
        let (file_path, cache_dir) = {
            let mut g = self.inner.lock().unwrap();
            if let Some(flag) = g.flags.get(id) {
                flag.store(true, Ordering::SeqCst);
            }
            let fp = g
                .tasks
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.file_path.clone())
                .unwrap_or_default();
            g.tasks.retain(|t| t.id != id);
            let cache = g.data_dir.join("downloads_cache").join(id);
            (fp, cache)
        };
        let _ = std::fs::remove_dir_all(&cache_dir);
        if delete_file && !file_path.is_empty() {
            let _ = std::fs::remove_file(&file_path);
        }
        self.persist_tasks();
        self.emit_list();
        self.pump();
    }

    pub fn clear_done(&self, delete_files: bool) {
        let files: Vec<String> = {
            let mut g = self.inner.lock().unwrap();
            let mut removed = Vec::new();
            g.tasks.retain(|t| {
                if t.status == DownloadStatus::Done {
                    if delete_files && !t.file_path.is_empty() {
                        removed.push(t.file_path.clone());
                    }
                    false
                } else {
                    true
                }
            });
            removed
        };
        for fp in files {
            let _ = std::fs::remove_file(fp);
        }
        self.persist_tasks();
        self.emit_list();
    }

    pub fn mark_exported(&self, id: &str, exported_path: String, exported_uri: String) {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                t.exported_path = exported_path;
                t.exported_uri = exported_uri;
                t.updated_at = now_ms();
            }
        }
        self.persist_tasks();
        self.emit_list();
    }

    fn update_task<F>(&self, id: &str, emit: bool, persist: bool, f: F)
    where
        F: FnOnce(&mut DownloadTask),
    {
        let snapshot = {
            let mut g = self.inner.lock().unwrap();
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                f(t);
                t.updated_at = now_ms();
                Some(t.clone())
            } else {
                None
            }
        };
        if persist {
            self.persist_tasks();
        }
        if emit {
            if let Some(ref snap) = snapshot {
                self.emit_one(snap);
            }
        }
    }

    fn pump(&self) {
        let mut to_start: Vec<(DownloadTask, Arc<AtomicBool>, PathBuf, PathBuf, Option<String>)> =
            Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            let max_c = g.config.max_concurrent.clamp(1, 4) as usize;
            let token = g
                .app
                .as_ref()
                .and_then(|a| a.try_state::<Api>().and_then(|api| api.session.token()));
            let save_dir = PathBuf::from(&g.config.save_dir);
            let cache_root = g.data_dir.join("downloads_cache");

            while g.running < max_c {
                // FIFO：从队尾找最早入队的 Queued 任务（因为新任务插在头部方便列表展示）
                let next_idx = g
                    .tasks
                    .iter()
                    .rposition(|t| t.status == DownloadStatus::Queued);
                let Some(idx) = next_idx else {
                    break;
                };
                g.tasks[idx].status = DownloadStatus::Downloading;
                g.tasks[idx].error.clear();
                g.tasks[idx].updated_at = now_ms();
                let task = g.tasks[idx].clone();
                let flag = Arc::new(AtomicBool::new(false));
                g.flags.insert(task.id.clone(), flag.clone());
                g.running += 1;
                to_start.push((
                    task,
                    flag,
                    save_dir.clone(),
                    cache_root.join(&g.tasks[idx].id),
                    token.clone(),
                ));
            }
        }

        if !to_start.is_empty() {
            self.persist_tasks();
            self.emit_list();
        }

        for (task, cancel, save_dir, cache_dir, token) in to_start {
            let mgr = self.clone();
            tauri::async_runtime::spawn(async move {
                mgr.run_task(task.clone(), cancel.clone(), save_dir, cache_dir, token)
                    .await;
                {
                    let mut g = mgr.inner.lock().unwrap();
                    g.flags.remove(&task.id);
                    g.running = g.running.saturating_sub(1);
                }
                mgr.persist_tasks();
                mgr.emit_list();
                mgr.pump();
            });
        }
    }

    async fn run_task(
        &self,
        mut task: DownloadTask,
        cancel: Arc<AtomicBool>,
        save_dir: PathBuf,
        cache_dir: PathBuf,
        token: Option<String>,
    ) {
        let id = task.id.clone();
        if let Err(e) = std::fs::create_dir_all(&cache_dir) {
            self.fail_task(&id, format!("创建缓存目录失败: {e}"));
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&save_dir) {
            self.fail_task(&id, format!("创建保存目录失败: {e}"));
            return;
        }

        // 1) 确保有上游播放地址
        if task.source_url.trim().is_empty() {
            match fetch_fresh_play_url(&task.kind, task.video_id, task.ep, token.as_deref()).await {
                Ok(u) => {
                    task.source_url = u.clone();
                    self.update_task(&id, false, true, |t| t.source_url = u);
                }
                Err(e) => {
                    self.fail_task(&id, format!("获取播放地址失败: {e}"));
                    return;
                }
            }
        }
        if cancel.load(Ordering::SeqCst) {
            self.pause_cleanup(&id);
            return;
        }

        // 2) 判断是 HLS (m3u8) 还是直链视频
        let is_hls = task.source_url.to_ascii_lowercase().contains(".m3u8");
        let res = if is_hls {
            self.download_hls(&mut task, &cancel, &save_dir, &cache_dir, token.as_deref())
                .await
        } else {
            self.download_direct(&task, &cancel, &save_dir, &cache_dir)
                .await
        };

        match res {
            Ok((final_path, file_size)) => {
                let _ = std::fs::remove_dir_all(&cache_dir);
                self.update_task(&id, true, true, |t| {
                    t.status = DownloadStatus::Done;
                    t.progress = 100.0;
                    t.downloaded_bytes = file_size;
                    t.total_bytes = file_size;
                    t.speed_bps = 0;
                    t.file_path = final_path.to_string_lossy().to_string();
                    t.error.clear();
                });
            }
            Err(TaskOutcome::Paused) => {
                self.pause_cleanup(&id);
            }
            Err(TaskOutcome::Error(msg)) => {
                self.fail_task(&id, msg);
            }
        }
    }

    fn pause_cleanup(&self, id: &str) {
        self.update_task(id, true, true, |t| {
            if t.status != DownloadStatus::Done {
                t.status = DownloadStatus::Paused;
                t.speed_bps = 0;
            }
        });
    }

    fn fail_task(&self, id: &str, msg: String) {
        self.update_task(id, true, true, |t| {
            t.status = DownloadStatus::Error;
            t.speed_bps = 0;
            t.error = msg;
        });
    }

    async fn download_hls(
        &self,
        task: &mut DownloadTask,
        cancel: &Arc<AtomicBool>,
        save_dir: &Path,
        cache_dir: &Path,
        token: Option<&str>,
    ) -> Result<(PathBuf, u64), TaskOutcome> {
        let id = task.id.clone();

        // 拉取 m3u8，若过期（403/410/401）自动刷新一次播放地址
        let (playlist_url, playlist_text) = match fetch_m3u8_resolved(&task.source_url).await {
            Ok(v) => v,
            Err(first_err) => {
                if let Ok(fresh) =
                    fetch_fresh_play_url(&task.kind, task.video_id, task.ep, token).await
                {
                    task.source_url = fresh.clone();
                    self.update_task(&id, false, true, |t| t.source_url = fresh);
                    fetch_m3u8_resolved(&task.source_url)
                        .await
                        .map_err(|e| TaskOutcome::Error(format!("拉取 m3u8 失败: {e}")))?
                } else {
                    return Err(TaskOutcome::Error(format!("拉取 m3u8 失败: {first_err}")));
                }
            }
        };

        if cancel.load(Ordering::SeqCst) {
            return Err(TaskOutcome::Paused);
        }

        let segments = parse_media_playlist(&playlist_url, &playlist_text);
        if segments.is_empty() {
            return Err(TaskOutcome::Error("播放列表中没有可下载的分片".to_string()));
        }

        // 预取所有不重复的 AES-128 key
        let mut key_cache: HashMap<String, [u8; 16]> = HashMap::new();
        for seg in &segments {
            if let Some(ref kuri) = seg.key_uri {
                if !key_cache.contains_key(kuri) {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(TaskOutcome::Paused);
                    }
                    let (_, kb) = fetch_bytes(kuri)
                        .await
                        .map_err(|e| TaskOutcome::Error(format!("拉取密钥失败: {e}")))?;
                    if kb.len() != 16 {
                        return Err(TaskOutcome::Error(format!(
                            "AES 密钥长度异常: {} 字节",
                            kb.len()
                        )));
                    }
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(&kb);
                    key_cache.insert(kuri.clone(), arr);
                }
            }
        }
        let key_cache = Arc::new(key_cache);

        let total_segs = segments.len() as u32;
        let done_counter = Arc::new(AtomicU32::new(0));
        let bytes_counter = Arc::new(AtomicU64::new(0));
        let mut pending = Vec::new();
        let mut ordered_paths = Vec::with_capacity(segments.len());

        for seg in segments {
            let seg_path = cache_dir.join(format!("seg_{:05}.ts", seg.index));
            ordered_paths.push(seg_path.clone());
            if let Ok(meta) = std::fs::metadata(&seg_path) {
                if meta.len() > 0 {
                    done_counter.fetch_add(1, Ordering::Relaxed);
                    bytes_counter.fetch_add(meta.len(), Ordering::Relaxed);
                    continue;
                }
            }
            pending.push((seg, seg_path));
        }

        // 立即同步一次已有进度（断点续传立刻显示已完成的比例）
        let init_done = done_counter.load(Ordering::Relaxed);
        let init_bytes = bytes_counter.load(Ordering::Relaxed);
        self.update_task(&id, true, true, |t| {
            t.total_segs = total_segs;
            t.done_segs = init_done;
            t.downloaded_bytes = init_bytes;
            t.progress = (init_done as f32 / total_segs as f32) * 95.0;
        });

        // 并发拉取剩余分片
        let sem = Arc::new(Semaphore::new(SEG_CONCURRENCY));
        let first_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let last_emit = Arc::new(Mutex::new((Instant::now(), init_bytes)));
        let mut handles = Vec::with_capacity(pending.len());

        for (seg, seg_path) in pending {
            let permit = sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| TaskOutcome::Error(e.to_string()))?;

            if cancel.load(Ordering::SeqCst) || first_error.lock().unwrap().is_some() {
                drop(permit);
                break;
            }

            let cancel_c = cancel.clone();
            let keys_c = key_cache.clone();
            let done_c = done_counter.clone();
            let bytes_c = bytes_counter.clone();
            let err_c = first_error.clone();
            let emit_c = last_emit.clone();
            let mgr_c = self.clone();
            let id_c = id.clone();

            handles.push(tauri::async_runtime::spawn(async move {
                let _permit = permit;
                if cancel_c.load(Ordering::SeqCst) || err_c.lock().unwrap().is_some() {
                    return;
                }
                match fetch_bytes(&seg.url).await {
                    Ok((_, raw)) => {
                        if cancel_c.load(Ordering::SeqCst) {
                            return;
                        }
                        let plain = if let Some(ref kuri) = seg.key_uri {
                            if let Some(key) = keys_c.get(kuri) {
                                let iv = seg.iv.unwrap_or_else(|| {
                                    let mut v = [0u8; 16];
                                    v[8..16].copy_from_slice(&seg.media_seq.to_be_bytes());
                                    v
                                });
                                match decrypt_aes128_cbc(&raw, key, &iv) {
                                    Some(d) => d,
                                    None => {
                                        let mut eg = err_c.lock().unwrap();
                                        if eg.is_none() {
                                            *eg = Some(format!("分片 {} 解密失败", seg.index));
                                        }
                                        return;
                                    }
                                }
                            } else {
                                raw
                            }
                        } else {
                            raw
                        };

                        let tmp = seg_path.with_extension("ts.tmp");
                        if let Err(e) = std::fs::write(&tmp, &plain).and_then(|_| std::fs::rename(&tmp, &seg_path)) {
                            let mut eg = err_c.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(format!("写入分片 {} 失败: {e}", seg.index));
                            }
                            return;
                        }

                        let d = done_c.fetch_add(1, Ordering::Relaxed) + 1;
                        let b = bytes_c.fetch_add(plain.len() as u64, Ordering::Relaxed) + plain.len() as u64;

                        // 每 250ms 或最后一帧推送一次进度
                        let should_emit = {
                            let mut lg = emit_c.lock().unwrap();
                            if d == total_segs || lg.0.elapsed() >= Duration::from_millis(250) {
                                let dt = lg.0.elapsed().as_secs_f64().max(0.05);
                                let db = b.saturating_sub(lg.1);
                                let speed = (db as f64 / dt) as u64;
                                *lg = (Instant::now(), b);
                                Some(speed)
                            } else {
                                None
                            }
                        };
                        if let Some(speed) = should_emit {
                            let pct = (d as f32 / total_segs as f32) * 95.0;
                            mgr_c.update_task(&id_c, true, false, |t| {
                                t.done_segs = d;
                                t.downloaded_bytes = b;
                                t.progress = pct;
                                t.speed_bps = speed;
                            });
                        }
                    }
                    Err(e) => {
                        let mut eg = err_c.lock().unwrap();
                        if eg.is_none() {
                            *eg = Some(format!("分片 {} 下载失败: {e}", seg.index));
                        }
                    }
                }
            }));
        }

        for h in handles {
            let _ = h.await;
        }

        if cancel.load(Ordering::SeqCst) {
            return Err(TaskOutcome::Paused);
        }
        if let Some(err) = first_error.lock().unwrap().take() {
            return Err(TaskOutcome::Error(err));
        }

        // 校验全部分片均已落盘
        for p in &ordered_paths {
            if !p.exists() {
                return Err(TaskOutcome::Error("部分分片缺失，请点击继续重试".to_string()));
            }
        }

        // 3) 封装为通用 MP4
        self.update_task(&id, true, true, |t| {
            t.status = DownloadStatus::Muxing;
            t.progress = 96.0;
            t.speed_bps = 0;
        });

        let base_name = if task.kind == "post" {
            sanitize_filename(&task.title)
        } else {
            sanitize_filename(&format!("{} - {}", task.title, task.ep_title))
        };
        let out_mp4 = save_dir.join(format!("{base_name}.mp4"));
        let out_ts = save_dir.join(format!("{base_name}.ts"));
        let cache_dir_owned = cache_dir.to_path_buf();

        let final_path = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
            // 优先纯 Rust 无损封装 MP4（Windows / Android 零依赖）
            if ts2mp4::remux_ts_files_to_mp4(&ordered_paths, &out_mp4, &cache_dir_owned).is_ok() {
                return Ok(out_mp4);
            }
            // 桌面端遇到 HEVC 等特殊流时回退系统 ffmpeg 无损 remux
            #[cfg(not(target_os = "android"))]
            {
                if remux_with_ffmpeg(&ordered_paths, &out_mp4, &cache_dir_owned).is_ok() {
                    return Ok(out_mp4);
                }
            }
            // 最终兜底：无损拼接 .ts，确保绝不白下
            concat_ts_files(&ordered_paths, &out_ts)?;
            Ok(out_ts)
        })
        .await
        .map_err(|e| TaskOutcome::Error(format!("封装任务异常: {e}")))?
        .map_err(TaskOutcome::Error)?;

        let file_size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        Ok((final_path, file_size))
    }

    async fn download_direct(
        &self,
        task: &DownloadTask,
        cancel: &Arc<AtomicBool>,
        save_dir: &Path,
        cache_dir: &Path,
    ) -> Result<(PathBuf, u64), TaskOutcome> {
        let id = task.id.clone();
        let part_path = cache_dir.join("direct.part");
        let existing_len = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);

        let referer = format!("{}/", crate::net::base());
        let mut req = crate::net::download_client()
            .get(&task.source_url)
            .header("Referer", &referer);
        if existing_len > 0 {
            req = req.header("Range", format!("bytes={existing_len}-"));
        }

        let mut resp = req
            .send()
            .await
            .map_err(|e| TaskOutcome::Error(crate::net::err_text(&e)))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(TaskOutcome::Error(format!("HTTP {status}")));
        }

        let append = status.as_u16() == 206 && existing_len > 0;
        let content_len = resp.content_length().unwrap_or(0);
        let total = if append {
            existing_len + content_len
        } else {
            content_len
        };
        let mut downloaded = if append { existing_len } else { 0 };

        let mut file = if append {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&part_path)
                .map_err(|e| TaskOutcome::Error(e.to_string()))?
        } else {
            File::create(&part_path).map_err(|e| TaskOutcome::Error(e.to_string()))?
        };

        let mut last_t = Instant::now();
        let mut last_b = downloaded;

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| TaskOutcome::Error(crate::net::err_text(&e)))?
        {
            if cancel.load(Ordering::SeqCst) {
                let _ = file.flush();
                return Err(TaskOutcome::Paused);
            }
            file.write_all(&chunk)
                .map_err(|e| TaskOutcome::Error(format!("写入失败: {e}")))?;
            downloaded += chunk.len() as u64;

            if last_t.elapsed() >= Duration::from_millis(250) {
                let dt = last_t.elapsed().as_secs_f64().max(0.05);
                let speed = (downloaded.saturating_sub(last_b) as f64 / dt) as u64;
                last_t = Instant::now();
                last_b = downloaded;
                let pct = if total > 0 {
                    (downloaded as f32 / total as f32) * 99.0
                } else {
                    0.0
                };
                self.update_task(&id, true, false, |t| {
                    t.downloaded_bytes = downloaded;
                    t.total_bytes = total;
                    t.progress = pct;
                    t.speed_bps = speed;
                });
            }
        }
        file.flush().map_err(|e| TaskOutcome::Error(e.to_string()))?;
        drop(file);

        let base_name = if task.kind == "post" {
            sanitize_filename(&task.title)
        } else {
            sanitize_filename(&format!("{} - {}", task.title, task.ep_title))
        };
        let out_mp4 = save_dir.join(format!("{base_name}.mp4"));
        if out_mp4.exists() {
            let _ = std::fs::remove_file(&out_mp4);
        }
        if std::fs::rename(&part_path, &out_mp4).is_err() {
            std::fs::copy(&part_path, &out_mp4)
                .map_err(|e| TaskOutcome::Error(format!("保存文件失败: {e}")))?;
            let _ = std::fs::remove_file(&part_path);
        }
        let size = std::fs::metadata(&out_mp4).map(|m| m.len()).unwrap_or(downloaded);
        Ok((out_mp4, size))
    }
}

enum TaskOutcome {
    Paused,
    Error(String),
}

/* ───────────────────────── HLS 解析与解密 ───────────────────────── */

struct SegmentSpec {
    index: usize,
    url: String,
    key_uri: Option<String>,
    iv: Option<[u8; 16]>,
    media_seq: u64,
}

fn absolutize(base: &str, target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        return target.to_string();
    }
    if let Ok(b) = url::Url::parse(base) {
        if let Ok(j) = b.join(target) {
            return j.to_string();
        }
    }
    target.to_string()
}

async fn fetch_m3u8_resolved(url: &str) -> Result<(String, String), String> {
    let (_, bytes) = fetch_bytes(url).await?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    if !text.contains("#EXTM3U") {
        return Err("返回内容不是有效的 m3u8".to_string());
    }
    // 如果是 Master Playlist，挑选带宽最高的一路
    if text.contains("#EXT-X-STREAM-INF") {
        let mut best_bw: u64 = 0;
        let mut best_url: Option<String> = None;
        let mut expect_uri = false;
        let mut cur_bw: u64 = 0;
        for raw in text.lines() {
            let line = raw.trim();
            if line.starts_with("#EXT-X-STREAM-INF:") {
                expect_uri = true;
                cur_bw = parse_attr(line, "BANDWIDTH")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if expect_uri && !line.is_empty() && !line.starts_with('#') {
                expect_uri = false;
                if best_url.is_none() || cur_bw >= best_bw {
                    best_bw = cur_bw;
                    best_url = Some(absolutize(url, line));
                }
            }
        }
        if let Some(sub_url) = best_url {
            let (_, sub_bytes) = fetch_bytes(&sub_url).await?;
            return Ok((sub_url, String::from_utf8_lossy(&sub_bytes).to_string()));
        }
    }
    Ok((url.to_string(), text))
}

fn parse_attr<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=");
    let pos = line.find(&needle)?;
    let rest = &line[pos + needle.len()..];
    if let Some(after_q) = rest.strip_prefix('"') {
        let end = after_q.find('"')?;
        Some(&after_q[..end])
    } else {
        let end = rest.find(',').unwrap_or(rest.len());
        Some(rest[..end].trim())
    }
}

fn parse_hex_iv(raw: &str) -> Option<[u8; 16]> {
    let hex = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    if hex.is_empty() || hex.len() > 32 {
        return None;
    }
    let padded = format!("{hex:0>32}");
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&padded[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_media_playlist(base_url: &str, text: &str) -> Vec<SegmentSpec> {
    let mut seq: u64 = 0;
    let mut cur_key_uri: Option<String> = None;
    let mut cur_iv: Option<[u8; 16]> = None;
    let mut out = Vec::new();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(n) = v.trim().parse::<u64>() {
                seq = n;
            }
        } else if line.starts_with("#EXT-X-KEY:") {
            let method = parse_attr(line, "METHOD").unwrap_or("NONE");
            if method.eq_ignore_ascii_case("NONE") {
                cur_key_uri = None;
                cur_iv = None;
            } else if method.eq_ignore_ascii_case("AES-128") {
                cur_key_uri = parse_attr(line, "URI").map(|u| absolutize(base_url, u));
                cur_iv = parse_attr(line, "IV").and_then(parse_hex_iv);
            }
        } else if !line.starts_with('#') {
            let idx = out.len();
            out.push(SegmentSpec {
                index: idx,
                url: absolutize(base_url, line),
                key_uri: cur_key_uri.clone(),
                iv: cur_iv,
                media_seq: seq + idx as u64,
            });
        }
    }
    out
}

fn decrypt_aes128_cbc(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Option<Vec<u8>> {
    if data.is_empty() || data.len() % 16 != 0 {
        return None;
    }
    let cipher = Aes128::new_from_slice(key).ok()?;
    let mut prev = *iv;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut ct = [0u8; 16];
        ct.copy_from_slice(chunk);
        let mut block = ct;
        cipher.decrypt_block((&mut block).into());
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev = ct;
    }
    let pad = *out.last().unwrap_or(&0) as usize;
    if pad > 0 && pad <= 16 && out.len() >= pad && out[out.len() - pad..].iter().all(|&b| b as usize == pad) {
        out.truncate(out.len() - pad);
    }
    Some(out)
}

async fn fetch_fresh_play_url(
    kind: &str,
    video_id: i64,
    ep: u32,
    token: Option<&str>,
) -> Result<String, String> {
    if kind == "post" {
        let v = edge("GET", &format!("/api/posts/{video_id}"), None, token).await?;
        v.get("video_url")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .ok_or_else(|| "帖子没有可下载的视频地址".to_string())
    } else {
        let v = edge(
            "GET",
            &format!("/api/videos/{video_id}/play?ep={ep}&page_texts=0"),
            None,
            token,
        )
        .await?;
        v.get("video_url")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .ok_or_else(|| "接口未返回播放地址".to_string())
    }
}

#[cfg(not(target_os = "android"))]
fn remux_with_ffmpeg(ts_files: &[PathBuf], output_mp4: &Path, work_dir: &Path) -> Result<(), String> {
    let list_file = work_dir.join("_ffmpeg_list.txt");
    let mut content = String::new();
    for p in ts_files {
        let escaped = p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
        content.push_str(&format!("file '{escaped}'\n"));
    }
    std::fs::write(&list_file, content).map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        &list_file.to_string_lossy(),
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        &output_mp4.to_string_lossy(),
    ]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd.status().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&list_file);
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg 退出码 {status}"))
    }
}

fn concat_ts_files(ts_files: &[PathBuf], output_ts: &Path) -> Result<(), String> {
    let mut out = File::create(output_ts).map_err(|e| format!("创建 TS 文件失败: {e}"))?;
    for p in ts_files {
        let data = std::fs::read(p).map_err(|e| format!("读取分片失败: {e}"))?;
        out.write_all(&data).map_err(|e| format!("合并分片失败: {e}"))?;
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

/* ───────────────────────── Tauri 命令 ───────────────────────── */

#[tauri::command]
pub async fn dl_list(mgr: State<'_, DownloadManager>) -> Result<Vec<DownloadTask>, String> {
    Ok(mgr.list())
}

#[tauri::command]
pub async fn dl_config(mgr: State<'_, DownloadManager>) -> Result<DownloadConfig, String> {
    Ok(mgr.config())
}

#[tauri::command]
pub async fn dl_set_config(
    mgr: State<'_, DownloadManager>,
    save_dir: Option<String>,
    max_concurrent: Option<u32>,
) -> Result<DownloadConfig, String> {
    mgr.set_config(save_dir, max_concurrent)
}

#[tauri::command]
pub async fn dl_enqueue(
    mgr: State<'_, DownloadManager>,
    items: Vec<EnqueueItem>,
) -> Result<Vec<DownloadTask>, String> {
    Ok(mgr.enqueue(items))
}

#[tauri::command]
pub async fn dl_pause(mgr: State<'_, DownloadManager>, id: String) -> Result<(), String> {
    mgr.pause(&id);
    Ok(())
}

#[tauri::command]
pub async fn dl_resume(mgr: State<'_, DownloadManager>, id: String) -> Result<(), String> {
    mgr.resume(&id);
    Ok(())
}

#[tauri::command]
pub async fn dl_pause_all(mgr: State<'_, DownloadManager>) -> Result<(), String> {
    mgr.pause_all();
    Ok(())
}

#[tauri::command]
pub async fn dl_resume_all(mgr: State<'_, DownloadManager>) -> Result<(), String> {
    mgr.resume_all();
    Ok(())
}

#[tauri::command]
pub async fn dl_remove(
    mgr: State<'_, DownloadManager>,
    id: String,
    delete_file: bool,
) -> Result<(), String> {
    mgr.remove(&id, delete_file);
    Ok(())
}

#[tauri::command]
pub async fn dl_clear_done(
    mgr: State<'_, DownloadManager>,
    delete_files: bool,
) -> Result<(), String> {
    mgr.clear_done(delete_files);
    Ok(())
}

#[tauri::command]
pub async fn dl_mark_exported(
    mgr: State<'_, DownloadManager>,
    id: String,
    exported_path: String,
    exported_uri: String,
) -> Result<(), String> {
    mgr.mark_exported(&id, exported_path, exported_uri);
    Ok(())
}

#[tauri::command]
pub async fn dl_open_folder(
    mgr: State<'_, DownloadManager>,
    path: Option<String>,
) -> Result<(), String> {
    let target = path
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| mgr.config().save_dir);
    open_local_path(&target)
}

#[cfg(target_os = "windows")]
fn open_local_path(target: &str) -> Result<(), String> {
    let p = Path::new(target);
    if p.is_file() {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", target))
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        let _ = std::fs::create_dir_all(p);
        std::process::Command::new("explorer")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
fn open_local_path(target: &str) -> Result<(), String> {
    let p = Path::new(target);
    let mut cmd = std::process::Command::new("open");
    if p.is_file() {
        cmd.arg("-R").arg(target);
    } else {
        let _ = std::fs::create_dir_all(p);
        cmd.arg(target);
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
fn open_local_path(target: &str) -> Result<(), String> {
    let p = Path::new(target);
    let dir = if p.is_file() {
        p.parent().unwrap_or(p)
    } else {
        let _ = std::fs::create_dir_all(p);
        p
    };
    std::process::Command::new("xdg-open")
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
fn open_local_path(_target: &str) -> Result<(), String> {
    Err("请在手机系统相册或文件管理 Movies/HGhub 中查看".to_string())
}
