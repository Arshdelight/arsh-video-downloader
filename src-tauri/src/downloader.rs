use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

use crate::parsehub_probe::{MediaItem, ProbeKind};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// Windows 下隐藏子进程的控制台窗口（GUI 程序拉起 yt-dlp 时会弹黑框）
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn new_command(ytdlp: &PathBuf) -> Command {
    let mut cmd = Command::new(ytdlp);
    // yt-dlp 是 Python 程序：管道输出默认走系统 ANSI（中文 Windows = GBK），
    // 强制 UTF-8，否则进度行里的中文文件名会产生非法字节流。
    // 注：PyInstaller bootloader 会忽略这些变量，实测输出仍是 GBK，
    // 解码端在 decode_bytes 里做了 GBK 回退
    cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// 解码 yt-dlp 的管道输出：合法 UTF-8 原样保留（-J 等机器可读输出），
/// 含非法字节时按 GBK 回退（中文 Windows 的 --print filepath 等人类
/// 可读输出随 ANSI 代码页）
fn decode_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
    }
}

/// 从整段分享文案里提取链接：只有 http(s)/www 开头的 token 才算，
/// 口令码、话题、标题等杂质直接丢弃，并去掉粘在链接尾部的中文标点。
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for token in text.split_whitespace() {
        let is_url =
            token.starts_with("http://") || token.starts_with("https://") || token.starts_with("www.");
        if !is_url {
            continue;
        }
        let cleaned = token
            .trim_end_matches([
                '，', '。', '！', '？', '；', '、', '）', '】', '》', '"', '"', '\u{2018}',
                '\u{2019}', '\'', '"',
            ])
            .to_string();
        if !cleaned.is_empty() && !urls.contains(&cleaned) {
            urls.push(cleaned);
        }
    }
    urls
}

const MAX_CONCURRENT: usize = 3;

pub const EVENT: &str = "tasks-changed";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: u64,
    pub url: String,
    pub title: String,
    /// pending | downloading | paused | done | canceled | error
    pub status: String,
    pub progress: f64,
    pub speed: String,
    /// 任务开始时的目录快照；中途改下载目录不影响进行中的任务
    pub dir: String,
    pub error: String,
    /// 下载完成后由 --print after_move:filepath 捕获的实际文件路径
    #[serde(default)]
    pub file_path: Option<String>,
}

pub struct Downloader {
    app: AppHandle,
    ytdlp: PathBuf,
    ffmpeg: Option<PathBuf>,
    download_dir: Mutex<String>,
    tasks: Mutex<Vec<Task>>,
    children: Mutex<HashMap<u64, Child>>,
    canceled: Mutex<HashSet<u64>>,
    paused: Mutex<HashSet<u64>>,
    next_id: AtomicU64,
    slots: (Mutex<usize>, Condvar),
    persist_path: Option<PathBuf>,
    persist_lock: Mutex<()>,
}

/// 解析 yt-dlp --newline 的进度行：
/// `[download]  42.3% of  10.53MiB at    3.13MiB/s ETA 00:03`
pub fn parse_progress(line: &str) -> Option<(f64, String)> {
    let rest = line.trim().strip_prefix("[download]")?.trim();
    let percent_part = rest.split_whitespace().next()?;
    let percent: f64 = percent_part.trim_end_matches('%').parse().ok()?;
    let mut speed = String::new();
    if let Some(i) = rest.find(" at ") {
        let tail = &rest[i + 4..];
        let s = tail.split(" ETA").next().unwrap_or("").trim();
        if !s.is_empty() && s != "Unknown" && s != "Unknown speed" {
            speed = s.to_string();
        }
    }
    Some((percent, speed))
}

/// 文件名安全化：去掉控制字符/零宽字符（抖音简介里常见，Windows 打开会 EINVAL）、
/// 替换文件系统非法字符、截断长度
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(*c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
        })
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    let short: String = trimmed.chars().take(80).collect();
    if short.is_empty() { "video".into() } else { short }
}

impl Downloader {
    pub fn new(
        app: AppHandle,
        ytdlp: PathBuf,
        ffmpeg: Option<PathBuf>,
        download_dir: String,
        persist_path: Option<PathBuf>,
        mut initial_tasks: Vec<Task>,
    ) -> Self {
        let mut next_id = 0u64;
        let mut tasks = Vec::new();
        for t in initial_tasks.drain(..) {
            let mut t = t;
            // 上次退出时还在排队/下载中的任务：进程已不在，标记为已暂停（可手动继续）
            if matches!(t.status.as_str(), "downloading" | "pending") {
                t.status = "paused".into();
                t.speed.clear();
            }
            next_id = next_id.max(t.id);
            tasks.push(t);
        }
        Self {
            app,
            ytdlp,
            ffmpeg,
            download_dir: Mutex::new(download_dir),
            tasks: Mutex::new(tasks),
            children: Mutex::new(HashMap::new()),
            canceled: Mutex::new(HashSet::new()),
            paused: Mutex::new(HashSet::new()),
            next_id: AtomicU64::new(next_id),
            slots: (Mutex::new(MAX_CONCURRENT), Condvar::new()),
            persist_path,
            persist_lock: Mutex::new(()),
        }
    }

    pub fn download_dir(&self) -> String {
        self.download_dir.lock().unwrap().clone()
    }

    pub fn set_download_dir(&self, dir: String) {
        *self.download_dir.lock().unwrap() = dir;
    }

    pub fn task(&self, id: u64) -> Option<Task> {
        self.tasks.lock().unwrap().iter().find(|t| t.id == id).cloned()
    }

    /// 解析任务对应的文件路径。file_path 缺失（旧版本下载的任务没有捕获）时，
    /// 按标题前缀在任务目录里扫描最近的匹配文件并回填。
    pub fn resolve_file_path(&self, id: u64) -> Result<(Task, PathBuf), String> {
        let task = self.task(id).ok_or("任务不存在")?;
        if let Some(fp) = task.file_path.clone() {
            if std::path::Path::new(&fp).exists() {
                return Ok((task, PathBuf::from(fp)));
            }
        }
        if task.status != "done" {
            return Err("文件尚未下载完成".into());
        }

        let dir = std::path::Path::new(&task.dir);
        let prefix: String = sanitize_filename(&task.title).chars().take(20).collect();
        let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
        let entries = std::fs::read_dir(dir).map_err(|e| format!("无法读取下载目录: {e}"))?;
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !name.starts_with(&prefix) {
                continue;
            }
            let ext_ok = matches!(
                p.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref(),
                Some("mp4" | "mkv" | "webm" | "mov" | "m4a" | "mp3" | "jpg" | "jpeg" | "png" | "webp")
            );
            if !ext_ok {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if best.as_ref().map(|(_, t)| modified > *t).unwrap_or(true) {
                best = Some((p, modified));
            }
        }

        let path = best.map(|(p, _)| p).ok_or("未在下载目录中找到对应的视频文件")?;
        self.update(id, |t| t.file_path = Some(path.to_string_lossy().into_owned()));
        self.persist();
        Ok((task, path))
    }

    pub fn tasks(&self) -> Vec<Task> {
        self.tasks.lock().unwrap().clone()
    }

    /// 任务列表落盘（进度条刷新不落盘，只在结构性变化/状态迁移时调用）
    pub fn persist(&self) {
        let Some(path) = &self.persist_path else { return };
        let tasks = self.tasks.lock().unwrap().clone();
        let json = serde_json::json!({ "tasks": tasks });
        let _lock = self.persist_lock.lock().unwrap();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, json.to_string());
    }

    pub fn add_task(self: &Arc<Self>, url: String) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.tasks.lock().unwrap().push(Task {
            id,
            url: url.clone(),
            title: url,
            status: "pending".into(),
            progress: 0.0,
            speed: String::new(),
            dir: self.download_dir(),
            error: String::new(),
            file_path: None,
        });
        self.emit_tasks();
        self.persist();
        let me = Arc::clone(self);
        thread::spawn(move || me.run(id));
        id
    }

    pub fn cancel_task(&self, id: u64) {
        self.canceled.lock().unwrap().insert(id);
        if let Some(child) = self.children.lock().unwrap().get_mut(&id) {
            let _ = child.kill();
        }
        // 任务可能还在等并发槽位（尚未起进程），补一次状态兜底
        self.update(id, |t| {
            if t.status == "pending" {
                t.status = "canceled".into();
            }
        });
        self.emit_tasks();
        self.persist();
    }

    /// 暂停：下载中 → 杀掉 yt-dlp（.part 文件保留，继续时断点续传）；
    /// 排队中 → 直接标记已暂停，轮到它时不启动
    pub fn pause_task(&self, id: u64) {
        let status = self.task(id).map(|t| t.status);
        match status.as_deref() {
            Some("downloading") => {
                self.paused.lock().unwrap().insert(id);
                if let Some(child) = self.children.lock().unwrap().get_mut(&id) {
                    let _ = child.kill();
                }
                // run() 收尾时落到 paused 并 emit
            }
            Some("pending") => {
                self.paused.lock().unwrap().insert(id);
                self.update(id, |t| {
                    t.status = "paused".into();
                    t.speed.clear();
                });
                self.emit_tasks();
                self.persist();
            }
            _ => {}
        }
    }

    /// 开始/继续：已暂停、失败、已取消的任务重新入队（yt-dlp 自动续传 .part）
    pub fn start_task(self: &Arc<Self>, id: u64) {
        let status = self.task(id).map(|t| t.status);
        if !matches!(status.as_deref(), Some("paused") | Some("error") | Some("canceled")) {
            return;
        }
        self.paused.lock().unwrap().remove(&id);
        self.canceled.lock().unwrap().remove(&id);
        self.update(id, |t| {
            t.status = "pending".into();
            t.error.clear();
        });
        self.emit_tasks();
        self.persist();
        let me = Arc::clone(self);
        thread::spawn(move || me.run(id));
    }

    /// 删除任务；进行中/排队中的先终止。不删除已下载的文件。
    pub fn delete_task(self: &Arc<Self>, id: u64) {
        let status = self.task(id).map(|t| t.status);
        if matches!(status.as_deref(), Some("downloading") | Some("pending")) {
            self.canceled.lock().unwrap().insert(id);
            self.paused.lock().unwrap().remove(&id);
            if let Some(child) = self.children.lock().unwrap().get_mut(&id) {
                let _ = child.kill();
            }
        }
        self.tasks.lock().unwrap().retain(|t| t.id != id);
        self.children.lock().unwrap().remove(&id);
        self.emit_tasks();
        self.persist();
    }

    /// 清空已结束（完成/取消/失败）的任务
    pub fn clear_finished(&self) -> usize {
        let mut tasks = self.tasks.lock().unwrap();
        let before = tasks.len();
        tasks.retain(|t| !matches!(t.status.as_str(), "done" | "canceled" | "error"));
        let removed = before - tasks.len();
        drop(tasks);
        if removed > 0 {
            self.emit_tasks();
            self.persist();
        }
        removed
    }

    fn run(self: Arc<Self>, id: u64) {
        // 等并发槽位
        let (lock, cvar) = &self.slots;
        let mut available = lock.lock().unwrap();
        while *available == 0 {
            available = cvar.wait(available).unwrap();
        }
        *available -= 1;
        drop(available);

        if self.canceled.lock().unwrap().contains(&id) {
            self.finish(id, "canceled");
            self.release_slot();
            self.emit_tasks();
            self.persist();
            return;
        }
        if self.paused.lock().unwrap().contains(&id) {
            self.finish(id, "paused");
            self.release_slot();
            self.emit_tasks();
            self.persist();
            return;
        }

        self.update(id, |t| {
            t.status = "downloading".into();
        });
        self.emit_tasks();

        let result = self.spawn_ytdlp(id);

        self.release_slot();
        let canceled = self.canceled.lock().unwrap().contains(&id);
        let paused = self.paused.lock().unwrap().contains(&id);
        match result {
            Ok(()) => {
                if canceled {
                    self.finish(id, "canceled");
                } else if paused {
                    self.finish(id, "paused");
                } else {
                    self.update(id, |t| {
                        t.status = "done".into();
                        t.progress = 100.0;
                        t.speed = String::new();
                    });
                }
            }
            Err(e) => {
                self.update(id, |t| {
                    if canceled {
                        t.status = "canceled".into();
                    } else if paused {
                        t.status = "paused".into();
                    } else {
                        t.status = "error".into();
                        t.error = e;
                    }
                });
            }
        }
        self.emit_tasks();
        self.persist();
    }

    /// 起进程下载，阻塞到进程退出。标题由 -J 探测，进度走 stdout。
    fn spawn_ytdlp(&self, id: u64) -> Result<(), String> {
        let (url, dir) = {
            let tasks = self.tasks.lock().unwrap();
            let t = tasks.iter().find(|t| t.id == id).ok_or("任务不存在")?;
            (t.url.clone(), t.dir.clone())
        };

        // 抖音：yt-dlp 的提取器无法过抖音风控（detail API 强制 a_bogus 签名，cookie 无关），
        // 走 ParseHub 解析 sidecar（上游库维护签名）拿直链。视频仍交 yt-dlp 下载，
        // 图文（图集）为图片直链，由本进程直接 HTTP 下载
        let is_douyin = url.contains("douyin.com");
        let mut images: Option<(String, Vec<MediaItem>)> = None;
        let (title, target, output_template) = if is_douyin {
            let outcome = crate::parsehub_probe::probe(&self.app, &url)?;
            let base = if outcome.name.is_empty() {
                sanitize_filename(&outcome.title)
            } else {
                sanitize_filename(&outcome.name)
            };
            match outcome.kind {
                ProbeKind::Video(video_url) => (outcome.title, video_url, format!("{base}.%(ext)s")),
                ProbeKind::Images(items) => {
                    images = Some((base.clone(), items));
                    (outcome.title, String::new(), String::new())
                }
            }
        } else {
            // 先探测标题（-J 只拿元数据，不下视频）
            let title = self.probe_title(&url)?;
            (title, url, "%(title)s [%(id)s].%(ext)s".to_string())
        };
        self.update(id, |t| t.title = title);
        if self.canceled.lock().unwrap().contains(&id) {
            return Ok(());
        }
        if self.paused.lock().unwrap().contains(&id) {
            return Ok(());
        }
        if let Some((base, items)) = images {
            return self.spawn_images(id, base, &items, &dir);
        }

        // 音视频分离的流（B站高清、Twitter 等）需要 ffmpeg 合并；
        // -f "bv*+ba/b"：最佳视频+最佳音频合并，无分离流时退回单文件格式
        let mut args: Vec<String> = vec![
            "-f".into(),
            "bv*+ba/b".into(),
            "--no-playlist".into(),
            "--newline".into(),
            "--no-warnings".into(),
            "--socket-timeout".into(),
            "30".into(),
            // Errno 22 两大来源的兜底：不回写文件 mtime；强制 Windows 安全文件名
            "--no-mtime".into(),
            "--windows-filenames".into(),
            // 下载完成后把实际文件路径打到 stdout（配合 --no-quiet 保留进度输出）
            "--print".into(),
            "after_move:filepath".into(),
            "--no-quiet".into(),
            "-P".into(),
            dir.clone(),
            "-o".into(),
            output_template.clone(),
        ];
        if let Some(ff) = &self.ffmpeg {
            args.push("--ffmpeg-location".into());
            args.push(ff.display().to_string());
        }
        args.push(target.clone());

        let mut child = new_command(&self.ytdlp)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("启动 yt-dlp 失败: {e}"))?;

        let stdout = child.stdout.take().ok_or("无法读取 yt-dlp 输出")?;
        let stderr = child.stderr.take();
        self.children.lock().unwrap().insert(id, child);

        // stderr 交给独立线程读净（按字节，容错编码），只留全文供出错时取上下文
        let last_err = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut stderr) = stderr {
            let last_err = Arc::clone(&last_err);
            thread::spawn(move || {
                let _ = stderr.read_to_end(&mut last_err.lock().unwrap());
            });
        }

        // 逐字节读行 + lossy 解码：绝不能因非法 UTF-8 提前 break——
        // 管道读端一旦关闭，yt-dlp 下一次写进度就会得到 Windows 的
        // EINVAL (22)，任务直接以 "Unable to download video" 失败
        let mut reader = BufReader::new(stdout);
        let mut raw: Vec<u8> = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(_) => {
                    let line = decode_bytes(&raw);
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('[') {
                        // --print after_move:filepath 的输出：裸路径行
                        if std::path::Path::new(trimmed).exists() {
                            let p = trimmed.to_string();
                            self.update(id, |t| t.file_path = Some(p));
                        }
                    }
                    if let Some((percent, speed)) = parse_progress(&line) {
                        self.update(id, |t| {
                            t.progress = percent;
                            t.speed = speed.clone();
                        });
                        self.emit_tasks();
                    }
                }
                Err(_) => break,
            }
        }

        let status = {
            let mut children = self.children.lock().unwrap();
            children.remove(&id)
        }
        .ok_or("任务句柄丢失")?
        .wait()
        .map_err(|e| e.to_string())?;

        if status.success() {
            return Ok(());
        }
        let raw = last_err.lock().unwrap().clone();
        let msg = decode_bytes(&raw);
        Err(if msg.trim().is_empty() {
            format!("yt-dlp 异常退出（{:?}）", status.code())
        } else {
            last_stderr_context(msg.as_bytes())
        })
    }

    /// 抖音图文：图片直链不经 yt-dlp，本进程直接 HTTP 下载。
    /// 命名对齐 ParseHub 图集约定：多图 `{序号:03d}_{名}.{ext}`，单图 `{名}.{ext}`。
    /// 取消/暂停没有子进程可杀，靠文件间与分块读循环里的标志位检查落位；
    /// 图片无断点续传，中断即丢弃 .part 重来。
    fn spawn_images(&self, id: u64, base: String, items: &[MediaItem], dir: &str) -> Result<(), String> {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_body(Some(Duration::from_secs(30)))
            .build()
            .into();
        let n = items.len();
        let mut completed = 0usize;
        for (i, item) in items.iter().enumerate() {
            let stem = if n == 1 { base.clone() } else { format!("{:03}_{}", i + 1, base) };
            let dest = std::path::Path::new(dir).join(format!("{stem}.{}", item.ext));
            self.download_file(&agent, id, item, &dest, completed, n, false)?;
            // 实况照片（LivePhoto）：静态图之外还有一段短视频轨
            if let (Some(_vu), Some(ve)) = (&item.video_url, &item.video_ext) {
                let vdest = std::path::Path::new(dir).join(format!("{stem}_video.{ve}"));
                self.download_file(&agent, id, item, &vdest, completed, n, true)?;
            }
            completed += 1;
        }
        Ok(())
    }

    /// 下载单个媒体文件（主链接失败时依次尝试备用链接）。
    /// `use_video_track`：取实况照片的 video_url/video_ext 而非静态图。
    fn download_file(
        &self,
        agent: &ureq::Agent,
        id: u64,
        item: &MediaItem,
        dest: &std::path::Path,
        completed: usize,
        total: usize,
        use_video_track: bool,
    ) -> Result<(), String> {
        let url = if use_video_track {
            item.video_url.clone().unwrap_or_default()
        } else {
            item.url.clone()
        };
        if url.is_empty() {
            return Err("媒体直链为空".into());
        }
        let mut urls = vec![url.as_str()];
        urls.extend(item.backup_urls.iter().map(String::as_str));

        let mut last_err = String::new();
        for url in urls {
            if self.canceled.lock().unwrap().contains(&id) || self.paused.lock().unwrap().contains(&id) {
                return Err("已中断".into());
            }
            match self.stream_file(agent, id, url, dest, completed, total) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if self.canceled.lock().unwrap().contains(&id) || self.paused.lock().unwrap().contains(&id) {
                        return Err("已中断".into());
                    }
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    /// 流式落盘一个 URL。进度按「已完成文件数 + 当前文件字节比例」折算；
    /// 成功后写回 file_path，供"打开文件/所在目录"定位。
    fn stream_file(
        &self,
        agent: &ureq::Agent,
        id: u64,
        url: &str,
        dest: &std::path::Path,
        completed: usize,
        total: usize,
    ) -> Result<(), String> {
        let resp = agent
            .get(url)
            .header("Referer", "https://www.douyin.com/")
            .call()
            .map_err(|e| format!("下载图片失败: {e}"))?;
        let content_len: u64 = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        let part = dest.with_extension(
            format!(
                "{}.part",
                dest.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default()
            ),
        );
        let write = |mut file: std::fs::File| -> Result<(), String> {
            let mut body = resp.into_body();
            let mut reader = body.as_reader();
            let mut buf = vec![0u8; 64 * 1024];
            let mut received: u64 = 0;
            let mut last = Instant::now();
            let mut last_bytes: u64 = 0;
            let mut speed = String::new();
            loop {
                if self.canceled.lock().unwrap().contains(&id) || self.paused.lock().unwrap().contains(&id) {
                    drop(file);
                    let _ = std::fs::remove_file(&part);
                    return Err("已中断".into());
                }
                let n = reader.read(&mut buf).map_err(|e| format!("读取响应失败: {e}"))?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).map_err(|e| format!("写入文件失败: {e}"))?;
                received += n as u64;
                let elapsed = last.elapsed().as_secs_f64();
                if elapsed >= 0.5 {
                    speed = fmt_speed((received - last_bytes) as f64 / elapsed);
                    last = Instant::now();
                    last_bytes = received;
                }
                let frac = if content_len > 0 {
                    received as f64 / content_len as f64
                } else {
                    0.0
                };
                self.update(id, |t| {
                    t.progress = ((completed as f64 + frac) / total.max(1) as f64 * 100.0).min(100.0);
                    t.speed = speed.clone();
                });
                self.emit_tasks();
            }
            if content_len > 0 && received < content_len {
                return Err(format!("下载不完整（{received}/{content_len} 字节）"));
            }
            Ok(())
        };

        let result = std::fs::File::create(&part)
            .map_err(|e| format!("创建文件失败: {e}"))
            .and_then(write);
        match result {
            Ok(()) => {
                if dest.exists() {
                    let _ = std::fs::remove_file(dest);
                }
                std::fs::rename(&part, dest).map_err(|e| format!("重命名文件失败: {e}"))?;
                self.update(id, |t| t.file_path = Some(dest.to_string_lossy().into_owned()));
                self.persist();
                Ok(())
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                Err(e)
            }
        }
    }

    fn probe_title(&self, url: &str) -> Result<String, String> {
        let out = new_command(&self.ytdlp)
            .args(["-J", "--no-playlist", "--no-warnings", "--socket-timeout", "30", url])
            .output()
            .map_err(|e| format!("启动 yt-dlp 失败: {e}"))?;
        if !out.status.success() {
            return Err(last_stderr_line(&out.stderr));
        }
        let v: serde_json::Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("解析元数据失败: {e}"))?;
        Ok(v["title"].as_str().unwrap_or(url).to_string())
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Task)) {
        let mut tasks = self.tasks.lock().unwrap();
        if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
            f(t);
        }
    }

    fn finish(&self, id: u64, status: &str) {
        self.update(id, |t| {
            t.status = status.into();
            t.speed = String::new();
        });
    }

    fn release_slot(&self) {
        *self.slots.0.lock().unwrap() += 1;
        self.slots.1.notify_one();
    }

    fn emit_tasks(&self) {
        let _ = self.app.emit(EVENT, self.tasks());
    }
}

/// 字节/秒 → 人类可读速度（对齐 yt-dlp 进度行的样式）
fn fmt_speed(bytes_per_sec: f64) -> String {
    const UNITS: [&str; 5] = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"];
    let mut v = bytes_per_sec.max(0.0);
    let mut unit = 0usize;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.2}{}", UNITS[unit])
}

fn last_stderr_line(stderr: &[u8]) -> String {
    let text = decode_bytes(stderr);
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("下载失败").trim().to_string()
}

/// 下载失败时保留 stderr 末尾几行作为任务错误信息，便于定位
fn last_stderr_context(stderr: &[u8]) -> String {
    let text = decode_bytes(stderr);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(4);
    let joined = lines[start..].join(" ｜ ");
    let mut chars: Vec<char> = joined.chars().collect();
    if chars.len() > 400 {
        chars = chars.split_off(chars.len() - 400);
    }
    if chars.is_empty() { "下载失败".into() } else { chars.into_iter().collect() }
}

#[cfg(test)]
mod tests {
    use super::{decode_bytes, extract_urls, parse_progress, sanitize_filename};

    /// yt-dlp 的 --print filepath 在中文 Windows 输出 GBK（"如何"= C8E7 BACE），
    /// decode_bytes 需将其正确还原；合法 UTF-8 输入必须原样保留
    #[test]
    fn decodes_gbk_output_lines() {
        let gbk: &[u8] = b"C:\\tmp\\\xc8\xe7\xba\xce.mp4";
        assert_eq!(decode_bytes(gbk), "C:\\tmp\\如何.mp4");
        assert_eq!(decode_bytes("C:\\tmp\\视频.mp4".as_bytes()), "C:\\tmp\\视频.mp4");
    }

    #[test]
    fn extracts_urls_from_share_text() {
        let text = "8.71 :7pm 01/14 CHi:/ D@u.FU 全网创一代择偶真心话，就听我这条就够了，笑死 # 情感 # 创一代  https://v.douyin.com/WkrVLq3vOFY/ 复制此链接，打开Dou音搜索，直接观看视频！";
        assert_eq!(extract_urls(text), vec!["https://v.douyin.com/WkrVLq3vOFY/"]);
    }

    #[test]
    fn trims_trailing_chinese_punctuation() {
        assert_eq!(
            extract_urls("好看 https://v.douyin.com/abc123，"),
            vec!["https://v.douyin.com/abc123"]
        );
    }

    #[test]
    fn dedupes_and_ignores_non_urls() {
        assert_eq!(extract_urls("https://a.com https://a.com # 情感 8.71"), vec!["https://a.com"]);
        assert!(extract_urls("没有链接 # 话题 8.71 :7pm").is_empty());
    }

    #[test]
    fn parses_percent_and_speed() {
        let (p, s) =
            parse_progress("[download]  42.3% of  10.53MiB at    3.13MiB/s ETA 00:03").unwrap();
        assert!((p - 42.3).abs() < 1e-9);
        assert_eq!(s, "3.13MiB/s");
    }

    #[test]
    fn handles_unknown_speed() {
        let (p, s) =
            parse_progress("[download]   1.0% of ~ 5.00MiB at Unknown speed ETA Unknown").unwrap();
        assert!((p - 1.0).abs() < 1e-9);
        assert_eq!(s, "");
    }

    #[test]
    fn rejects_non_progress_lines() {
        assert!(parse_progress("[download] Destination: C:\\a.mp4").is_none());
        assert!(parse_progress("[generic] Falling back...").is_none());
    }

    #[test]
    fn sanitizes_invisible_and_illegal_chars() {
        // 零宽字符 / 双向控制符（抖音简介常见）会被 Windows open() 以 EINVAL 拒绝
        assert_eq!(
            sanitize_filename("当羊羊\u{200b}撞车\u{202e}S1: 对局*好看?"),
            "当羊羊撞车S1_ 对局_好看_"
        );
        assert_eq!(sanitize_filename("  尾巴点.  "), "尾巴点");
        assert_eq!(sanitize_filename("\u{200b}\u{feff}"), "video");
    }
}
