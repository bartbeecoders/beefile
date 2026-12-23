//! `beefile --mcp`: a Model Context Protocol server over stdio, so AI agents
//! (Claude Code, Grok, …) can sort photos and work on MEGA through BeeFile.
//!
//! What agents may do, by design:
//! - Local files: read only. Listing, scanning, previews. Nothing local is
//!   changed, moved or deleted; metadata goes into copies in a staging folder.
//! - MEGA: list, upload, make folders, move, rename, set descriptions and
//!   tags, and move to the Rubbish Bin. No permanent delete.
//! - MEGA login: never. The server uses the session saved by BeeFile's window.
//!
//! Heavy work (scans, imports, uploads) runs as background jobs: a tool
//! starts one and returns its id, `job_status` follows it.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cloud::{self, Mega, Progress, Uploaded};
use crate::media::{self, Plan, Status};

const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "\
BeeFile gives access to local files (read only) and the user's MEGA cloud drive.
MEGA paths start with mega:, e.g. mega:/Photos/2018/04. Local paths are absolute.

To import and tidy photos:
1. scan_media on a local folder (a job; follow it with job_status). It reads
   EXIF and video dates, dates in file and folder names, and finds duplicates.
2. plan_import turns the scan into a plan: year/month folders, dated names,
   duplicates and non-media skipped, missing dates written into the copies.
3. Show the person plan_import's summary and some plan_show pages. Adjust with
   plan_update (destinations, skips, dates, descriptions, tags; one entry or a
   whole source folder at once). Use preview_image to look at photos when
   writing descriptions or tags.
4. Only when the person agrees, plan_run (a job). It can be run again: it skips
   what is already uploaded.

Originals are never changed. MEGA blocks accounts that send too many requests:
prefer one plan or one bulk call over many small calls, and do not retry in a
loop after errors.";

pub fn serve() {
    let mut server = Server::default();
    // The window's Tasks page shows these jobs, and can stop them.
    let shown = Arc::clone(&server.jobs);
    let alive = Arc::new(AtomicBool::new(true));
    let ticking = Arc::clone(&alive);
    let publisher = std::thread::spawn(move || {
        while ticking.load(Ordering::Relaxed) {
            let jobs: Vec<Arc<Job>> = shown.lock().unwrap().values().cloned().collect();
            publish_jobs(&jobs);
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => server.handle(&message),
            Err(err) => Some(json!({
                "jsonrpc": "2.0", "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {err}") }
            })),
        };
        if let Some(reply) = reply {
            let _ = writeln!(stdout, "{reply}");
            let _ = stdout.flush();
        }
    }
    // The client went away. Running jobs stop with the process; plan_run
    // continues where it stopped when run again.
    alive.store(false, Ordering::Relaxed);
    let _ = publisher.join();
    crate::tasks::unpublish();
}

/// What the window's Tasks page calls a job.
fn job_title(kind: &str) -> &'static str {
    match kind {
        "scan_media" => "Scanning photos and videos (MCP)",
        "plan_run" => "Importing to MEGA (MCP)",
        crate::phone::JOB => "Importing iPhone photos to MEGA",
        "mega_upload" => "Uploading to MEGA (MCP)",
        _ => "Job (MCP)",
    }
}

/// Share the jobs with the window, and take the stops it asked for.
/// Jobs that ended more than 15 minutes ago are left out.
fn publish_jobs(jobs: &[Arc<Job>]) {
    let running: Vec<String> = jobs
        .iter()
        .filter(|job| matches!(*job.state.lock().unwrap(), JobState::Running(_)))
        .map(|job| job.id.clone())
        .collect();
    for id in crate::tasks::take_cancels(&running) {
        if let Some(job) = jobs.iter().find(|job| job.id == id) {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
    let mut out = Vec::new();
    for job in jobs {
        let state = job.state.lock().unwrap().clone();
        let ended = *job.ended.lock().unwrap();
        if ended.is_some_and(|at| at.elapsed() > Duration::from_secs(15 * 60)) {
            continue;
        }
        let progress = job.progress.lock().unwrap().clone();
        let (state, mut detail) = match state {
            JobState::Running(now) if job.cancel.load(Ordering::Relaxed) => ("cancelling", now),
            JobState::Running(now) => ("running", now),
            JobState::Done(_) => ("done", String::from("Done")),
            JobState::Failed(err) => ("failed", err),
        };
        let mut fraction = None;
        if state == "running" || state == "cancelling" {
            if let Some(progress) = &progress {
                let text = progress.text();
                detail = if detail.is_empty() { text } else { format!("{text}  ·  {detail}") };
                fraction = progress.fraction();
            } else {
                let done = job.counter.done.load(Ordering::Relaxed);
                let total = job.counter.total.load(Ordering::Relaxed);
                if total > 0 {
                    detail = format!("{done} of {total} files");
                    fraction = Some((done as f64 / total as f64).clamp(0.0, 1.0) as f32);
                }
            }
        }
        out.push(crate::tasks::Remote {
            pid: 0,
            id: job.id.clone(),
            title: job_title(job.kind).to_string(),
            detail,
            state: state.to_string(),
            fraction,
            started: crate::tasks::unix_at(job.started),
            ended: ended.map(crate::tasks::unix_at),
        });
    }
    crate::tasks::publish(&out);
}

#[derive(Default)]
struct Server {
    mega: Option<(Arc<Mega>, async_channel::Receiver<()>)>,
    jobs: Arc<Mutex<HashMap<String, Arc<Job>>>>,
}

pub struct Job {
    id: String,
    kind: &'static str,
    started: Instant,
    pub cancel: Arc<AtomicBool>,
    pub counter: Arc<media::Counter>,
    progress: Mutex<Option<Arc<Progress>>>,
    state: Mutex<JobState>,
    /// When it stopped running.
    ended: Mutex<Option<Instant>>,
}

#[derive(Clone)]
enum JobState {
    Running(String),
    Done(Value),
    Failed(String),
}

impl Job {
    /// What it is doing now, for whoever watches.
    pub fn say(&self, now: impl Into<String>) {
        *self.state.lock().unwrap() = JobState::Running(now.into());
    }
}

impl Server {
    fn handle(&mut self, message: &Value) -> Option<Value> {
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        // Notifications (no id) need no answer.
        let id = id?;
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => Ok(self.call(&params)),
            "resources/list" => Ok(json!({ "resources": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            _ => Err((-32601, format!("Unknown method {method}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message }
            }),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
        let version = PROTOCOLS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOLS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "beefile", "version": crate::version::label() },
            "instructions": INSTRUCTIONS,
        })
    }

    fn call(&mut self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let result = match name {
            "status" => self.status(),
            "list_local" => list_local(&args),
            "list_mega" => self.list_mega(&args),
            "scan_media" => self.scan_media(&args),
            "job_status" => self.job_status(&args),
            "job_cancel" => self.job_cancel(&args),
            "plan_import" => plan_import(&args),
            "plan_show" => plan_show(&args),
            "plan_update" => plan_update(&args),
            "plan_run" => self.plan_run(&args),
            "preview_image" => return self.preview_image(&args),
            "mega_mkdir" => self.mega_mkdir(&args),
            "mega_upload" => self.mega_upload(&args),
            "mega_move" => self.mega_move(&args),
            "mega_rename" => self.mega_rename(&args),
            "mega_trash" => self.mega_trash(&args),
            "mega_set_metadata" => self.mega_set_metadata(&args),
            _ => Err(format!("Unknown tool {name}")),
        };
        match result {
            Ok(value) => text_result(&value, false),
            Err(err) => text_result(&Value::String(err), true),
        }
    }

    /// The MEGA connection, made on first use from the saved session.
    fn mega(&mut self) -> Result<Arc<Mega>, String> {
        if self.mega.is_none() {
            let (mega, rx) = Mega::new();
            self.mega = Some((Arc::new(mega), rx));
        }
        let mega = Arc::clone(&self.mega.as_ref().unwrap().0);
        mega.connect_and_wait(Duration::from_secs(120))?;
        Ok(mega)
    }

    fn status(&mut self) -> Result<Value, String> {
        let mega = match self.mega() {
            Ok(mega) => {
                let quota = mega.quota().map(|(used, total)| {
                    json!({
                        "used": crate::format::format_size(used),
                        "total": crate::format::format_size(total),
                        "free": crate::format::format_size(total.saturating_sub(used)),
                    })
                });
                json!({ "connected": true, "quota": quota })
            }
            Err(err) => json!({ "connected": false, "reason": err }),
        };
        Ok(json!({
            "mega": mega,
            "exiv2_installed": media::have_exiv2(),
            "plans_folder": media::state_dir().join("plans"),
            "jobs": self.jobs.lock().unwrap().values().map(|job| job_json(job)).collect::<Vec<_>>(),
        }))
    }

    fn list_mega(&mut self, args: &Value) -> Result<Value, String> {
        let path = mega_path(args, "path")?;
        let mega = self.mega()?;
        let items = mega
            .list(&path)
            .ok_or_else(|| format!("No folder {} on MEGA", path.display()))?;
        let (offset, limit) = page(args, 200);
        let total = items.len();
        let mut items = items;
        items.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        let list: Vec<Value> = items
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|item| {
                let mut out = json!({
                    "name": item.name,
                    "type": if item.is_dir { "folder" } else { "file" },
                });
                if item.is_dir {
                    if let Some(usage) = mega.usage(&item.path) {
                        out["files"] = json!(usage.files);
                        out["size"] = json!(crate::format::format_size(usage.bytes));
                    }
                } else {
                    out["size"] = json!(crate::format::format_size(item.size));
                    if let Some(modified) = item.modified {
                        out["modified"] = json!(crate::format::format_mtime(modified));
                    }
                }
                if let Some(description) = item.description {
                    out["description"] = json!(description);
                }
                if !item.tags.is_empty() {
                    out["tags"] = json!(item.tags);
                }
                out
            })
            .collect();
        Ok(json!({ "path": path, "total": total, "offset": offset, "items": list }))
    }

    fn scan_media(&mut self, args: &Value) -> Result<Value, String> {
        let root = local_path(args, "path")?;
        if !root.is_dir() {
            return Err(format!("{} is not a folder", root.display()));
        }
        let id = media::new_id("scan");
        let scan_id = id.clone();
        self.spawn(id, "scan_media", move |job| {
            let scan = media::scan(&root, scan_id, &job.cancel, &job.counter)?;
            media::save(&media::scan_path(&scan.id), &scan)?;
            Ok(media::scan_summary(&scan))
        })
    }

    fn job_status(&self, args: &Value) -> Result<Value, String> {
        let id = string(args, "job_id")?;
        let jobs = self.jobs.lock().unwrap();
        let job = jobs.get(&id).ok_or_else(|| format!("No job {id}"))?;
        Ok(job_json(job))
    }

    fn job_cancel(&self, args: &Value) -> Result<Value, String> {
        let id = string(args, "job_id")?;
        let jobs = self.jobs.lock().unwrap();
        let job = jobs.get(&id).ok_or_else(|| format!("No job {id}"))?;
        job.cancel.store(true, Ordering::Relaxed);
        Ok(json!({ "job_id": id, "cancelling": true, "note": "The file in progress finishes first." }))
    }

    fn plan_run(&mut self, args: &Value) -> Result<Value, String> {
        let id = string(args, "plan_id")?;
        let plan: Plan = media::load(&media::plan_path(&id))?;
        let running = self.jobs.lock().unwrap().values().any(|job| {
            job.kind == "plan_run"
                && job.id.ends_with(&id)
                && matches!(*job.state.lock().unwrap(), JobState::Running(_))
        });
        if running {
            return Err(format!("{id} is already running"));
        }
        let mega = self.mega()?;
        self.spawn(format!("run-{id}"), "plan_run", move |job| run_plan(plan, &mega, job, &mut |_| None))
    }

    fn preview_image(&mut self, args: &Value) -> Value {
        let result = (|| -> Result<Vec<u8>, String> {
            let path = PathBuf::from(string(args, "path")?);
            let max = args.get("max_size").and_then(Value::as_u64).unwrap_or(768).clamp(128, 1600) as u32;
            let local = if cloud::is_remote(&path) {
                let mega = self.mega()?;
                let item = mega.stat(&path).ok_or("Not on MEGA")?;
                if item.size > 64 * 1024 * 1024 {
                    return Err("Too large to preview".into());
                }
                let cache = cloud::cache_path(&path);
                if std::fs::metadata(&cache).map(|m| m.len()).ok() != Some(item.size) {
                    mega.download_quietly(&path, &cache)?;
                }
                cache
            } else {
                if !path.is_absolute() {
                    return Err("Give an absolute path".into());
                }
                path
            };
            media::preview_jpeg(&local, max)
        })();
        match result {
            Ok(jpeg) => {
                use base64::prelude::{Engine, BASE64_STANDARD};
                json!({ "content": [{
                    "type": "image", "mimeType": "image/jpeg", "data": BASE64_STANDARD.encode(jpeg)
                }]})
            }
            Err(err) => text_result(&Value::String(err), true),
        }
    }

    fn mega_mkdir(&mut self, args: &Value) -> Result<Value, String> {
        let path = mega_path(args, "path")?;
        self.mega()?.ensure_folder(&path)?;
        Ok(json!({ "created": path }))
    }

    fn mega_upload(&mut self, args: &Value) -> Result<Value, String> {
        let sources = paths(args, "sources")?;
        for source in &sources {
            if cloud::is_remote(source) || !source.is_absolute() {
                return Err(format!("Sources must be absolute local paths: {}", source.display()));
            }
        }
        let into = mega_path(args, "into")?;
        let mega = self.mega()?;
        mega.ensure_folder(&into)?;
        self.spawn(media::new_id("upload"), "mega_upload", move |_job| {
            mega.upload_into(&sources, &into).map(Value::String)
        })
    }

    fn mega_move(&mut self, args: &Value) -> Result<Value, String> {
        let sources = paths(args, "paths")?;
        if sources.len() > 500 {
            return Err("At most 500 paths per call".into());
        }
        if let Some(path) = sources.iter().find(|path| !cloud::is_remote(path) || cloud::is_root(path)) {
            return Err(format!("Not a MEGA item: {}", path.display()));
        }
        let into = mega_path(args, "into")?;
        let mega = self.mega()?;
        mega.ensure_folder(&into)?;
        mega.move_into(&sources, &into).map(Value::String)
    }

    fn mega_rename(&mut self, args: &Value) -> Result<Value, String> {
        let path = mega_path(args, "path")?;
        let name = string(args, "new_name")?;
        if cloud::is_root(&path) {
            return Err("The Cloud Drive cannot be renamed".into());
        }
        crate::model::validate_name(&name)?;
        self.mega()?.rename(&path, &name)?;
        Ok(json!({ "renamed": path, "to": name }))
    }

    fn mega_trash(&mut self, args: &Value) -> Result<Value, String> {
        let list = paths(args, "paths")?;
        if list.len() > 500 {
            return Err("At most 500 paths per call".into());
        }
        if let Some(path) = list.iter().find(|path| !cloud::is_remote(path) || cloud::is_root(path)) {
            return Err(format!("Not a MEGA item: {}", path.display()));
        }
        self.mega()?.trash(&list).map(Value::String)
    }

    fn mega_set_metadata(&mut self, args: &Value) -> Result<Value, String> {
        let items = args
            .get("items")
            .and_then(Value::as_array)
            .ok_or("items: a list of {path, description?, tags?}")?;
        if items.len() > 250 {
            return Err("At most 250 items per call".into());
        }
        let mut changes = Vec::new();
        for item in items {
            let path = mega_path(item, "path")?;
            let description = item.get("description").and_then(Value::as_str).map(str::to_string);
            let tags = item.get("tags").and_then(Value::as_array).map(|tags| {
                tags.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>()
            });
            changes.push((path, description, tags));
        }
        let results = self.mega()?.set_metadata(&changes)?;
        let failed: Vec<Value> = changes
            .iter()
            .zip(&results)
            .filter_map(|((path, _, _), result)| {
                result.as_ref().err().map(|err| json!({ "path": path, "error": err }))
            })
            .collect();
        Ok(json!({ "updated": results.iter().filter(|r| r.is_ok()).count(), "failed": failed }))
    }

    fn spawn(
        &mut self,
        id: String,
        kind: &'static str,
        work: impl FnOnce(&Job) -> Result<Value, String> + Send + 'static,
    ) -> Result<Value, String> {
        let job = Arc::new(Job {
            id: id.clone(),
            kind,
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            counter: Arc::new(media::Counter::default()),
            progress: Mutex::new(None),
            state: Mutex::new(JobState::Running(String::new())),
            ended: Mutex::new(None),
        });
        self.jobs.lock().unwrap().insert(id.clone(), Arc::clone(&job));
        std::thread::spawn(move || {
            let result = work(&job);
            *job.state.lock().unwrap() = match result {
                Ok(value) => JobState::Done(value),
                Err(err) => JobState::Failed(err),
            };
            *job.ended.lock().unwrap() = Some(Instant::now());
        });
        Ok(json!({ "job_id": id, "started": kind, "next": "Follow it with job_status." }))
    }
}

fn job_json(job: &Job) -> Value {
    let elapsed = job.started.elapsed().as_secs();
    let mut out = json!({ "job_id": job.id, "kind": job.kind, "seconds": elapsed });
    let state = job.state.lock().unwrap().clone();
    match state {
        JobState::Running(note) => {
            out["state"] = json!(if job.cancel.load(Ordering::Relaxed) { "cancelling" } else { "running" });
            if !note.is_empty() {
                out["now"] = json!(note);
            }
        }
        JobState::Done(result) => {
            out["state"] = json!("done");
            out["result"] = result;
        }
        JobState::Failed(err) => {
            out["state"] = json!("failed");
            out["error"] = json!(err);
        }
    }
    if let Some(progress) = job.progress.lock().unwrap().as_ref() {
        let (files_done, files, bytes_done, bytes) = progress.snapshot();
        out["files"] = json!(format!("{files_done} of {files}"));
        out["bytes"] = json!(format!(
            "{} of {}",
            crate::format::format_size(bytes_done),
            crate::format::format_size(bytes)
        ));
        if let Some(rate) = bytes_done.checked_div(elapsed) {
            out["speed"] = json!(format!("{}/s", crate::format::format_size(rate)));
        }
    } else {
        let done = job.counter.done.load(Ordering::Relaxed);
        let total = job.counter.total.load(Ordering::Relaxed);
        if total > 0 {
            out["progress"] = json!(format!("{done} of {total}"));
        }
    }
    out
}

/// Upload what a plan says. Safe to run again: done and existing entries
/// are skipped, failed ones are tried again. The plan file records it all.
/// `after` sees each entry once it was tried, and can end the run with a reason.
pub fn run_plan(
    mut plan: Plan,
    mega: &Mega,
    job: &Job,
    after: &mut dyn FnMut(&media::PlanEntry) -> Option<String>,
) -> Result<Value, String> {
    let exiv2 = media::have_exiv2();
    let staging = media::staging_dir(&plan.id);
    let todo: Vec<usize> = plan
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.skip && matches!(e.status, Status::Pending | Status::Failed))
        .map(|(index, _)| index)
        .collect();
    let bytes = todo.iter().map(|&i| plan.entries[i].size).sum();
    let progress = Progress::new("Uploading", todo.len() as u64, bytes);
    *job.progress.lock().unwrap() = Some(Arc::clone(&progress));
    let (mut done, mut existed, mut failed, mut in_a_row) = (0u64, 0u64, 0u64, 0u32);
    let mut stopped = None;
    for (n, &index) in todo.iter().enumerate() {
        if job.cancel.load(Ordering::Relaxed) {
            stopped = Some("cancelled".to_string());
            break;
        }
        if let cloud::Status::Failed(err) = mega.status() {
            stopped = Some(format!("MEGA stopped: {err}"));
            break;
        }
        let round = Instant::now();
        let entry = plan.entries[index].clone();
        *job.state.lock().unwrap() = JobState::Running(entry.dest.display().to_string());
        let result = (|| -> Result<Uploaded, String> {
            let copy = if exiv2 { media::prepare_copy(&entry, &staging)? } else { None };
            let source = copy.as_deref().unwrap_or(&entry.source);
            let tags = (!entry.tags.is_empty()).then_some(entry.tags.as_slice());
            let result = mega.upload_file_to(source, &entry.dest, entry.description.as_deref(), tags, Some(&progress));
            if let Some(copy) = copy {
                let _ = std::fs::remove_file(copy);
            }
            result
        })();
        let target = &mut plan.entries[index];
        match result {
            Ok(Uploaded::Done) => {
                target.status = Status::Done;
                target.error = None;
                done += 1;
                in_a_row = 0;
            }
            Ok(Uploaded::Exists) => {
                target.status = Status::Exists;
                target.error = None;
                progress.skip(entry.size);
                existed += 1;
                in_a_row = 0;
            }
            // Stopped part way through this file: not its fault.
            Err(_) if job.cancel.load(Ordering::Relaxed) => {
                stopped = Some("cancelled".to_string());
            }
            Err(err) => {
                target.status = Status::Failed;
                target.error = Some(err.clone());
                progress.skip(entry.size);
                failed += 1;
                in_a_row += 1;
                if in_a_row >= 5 {
                    stopped = Some(format!("5 failures in a row, last: {err}"));
                }
            }
        }
        if let Some(reason) = after(&plan.entries[index]) {
            stopped = Some(reason);
        }
        if n % 10 == 9 || stopped.is_some() {
            media::save(&media::plan_path(&plan.id), &plan)?;
        }
        if stopped.is_some() {
            break;
        }
        // Gentle on MEGA: at most about three files a second.
        if let Some(rest) = Duration::from_millis(300).checked_sub(round.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    media::save(&media::plan_path(&plan.id), &plan)?;
    let _ = std::fs::remove_dir_all(&staging);
    let mut result = json!({
        "plan_id": plan.id,
        "uploaded": done,
        "already_there": existed,
        "failed": failed,
        "metadata_written": if exiv2 { "yes" } else { "no: exiv2 is not installed, files went up unchanged" },
    });
    if let Some(reason) = stopped {
        result["stopped"] = json!(reason);
        result["next"] = json!("plan_run again continues where this stopped.");
    }
    if failed > 0 {
        result["see_failures"] = json!("plan_show with filter \"failed\"");
    }
    Ok(result)
}

/// The same job from the command line: `beefile --run-plan ID`.
pub fn run_plan_cli(id: &str) -> Result<(), String> {
    let plan: Plan = media::load(&media::plan_path(id))?;
    let (mega, _rx) = Mega::new();
    mega.connect_and_wait(Duration::from_secs(120))?;
    let result = run_job(id, "plan_run", false, |job| run_plan(plan, &mega, job, &mut |_| None))?;
    println!("{}", serde_json::to_string_pretty(&result).unwrap_or_default());
    Ok(())
}

/// Run one job as this process's only work: shown on the window's Tasks
/// page, which can stop it, and with progress on stderr. `stop_at_once`: a
/// stop also cuts off the file being uploaded.
pub fn run_job<T>(
    id: &str,
    kind: &'static str,
    stop_at_once: bool,
    work: impl FnOnce(&Job) -> Result<T, String>,
) -> Result<T, String> {
    let job = Job {
        id: id.to_string(),
        kind,
        started: Instant::now(),
        cancel: Arc::new(AtomicBool::new(false)),
        counter: Arc::new(media::Counter::default()),
        progress: Mutex::new(None),
        state: Mutex::new(JobState::Running(String::new())),
        ended: Mutex::new(None),
    };
    let job = Arc::new(job);
    let ticker = Arc::clone(&job);
    let watch = std::thread::spawn(move || {
        let mut tick = 0u32;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            publish_jobs(std::slice::from_ref(&ticker));
            if stop_at_once && ticker.cancel.load(Ordering::Relaxed) {
                crate::fsops::request_cancel();
            }
            let state = ticker.state.lock().unwrap().clone();
            let JobState::Running(now) = state else { break };
            tick += 1;
            if tick % 2 == 0 {
                if let Some(progress) = ticker.progress.lock().unwrap().as_ref() {
                    eprintln!("{}  {now}", progress.text());
                }
            }
        }
    });
    let result = work(&job);
    *job.state.lock().unwrap() = JobState::Done(Value::Null);
    let _ = watch.join();
    crate::tasks::unpublish();
    result
}

// ---------------------------------------------------------------------------
// Tools that need no MEGA

fn list_local(args: &Value) -> Result<Value, String> {
    let path = local_path(args, "path")?;
    let (offset, limit) = page(args, 200);
    let mut entries: Vec<(String, bool, u64)> = std::fs::read_dir(&path)
        .map_err(|err| format!("{}: {err}", path.display()))?
        .flatten()
        .map(|entry| {
            let meta = entry.metadata().ok();
            (
                entry.file_name().to_string_lossy().into_owned(),
                meta.as_ref().is_some_and(|m| m.is_dir()),
                meta.map(|m| m.len()).unwrap_or(0),
            )
        })
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| crate::model::natural_cmp(&a.0, &b.0)));
    let total = entries.len();
    let items: Vec<Value> = entries
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(name, dir, size)| {
            if dir {
                json!({ "name": name, "type": "folder" })
            } else {
                json!({ "name": name, "type": "file", "size": crate::format::format_size(size) })
            }
        })
        .collect();
    Ok(json!({ "path": path, "total": total, "offset": offset, "items": items }))
}

fn plan_import(args: &Value) -> Result<Value, String> {
    let scan_id = string(args, "scan_id")?;
    let scan: media::Scan = media::load(&media::scan_path(&scan_id))?;
    let dest_root = mega_path(args, "dest")?;
    let options = media::PlanOptions {
        dest_root,
        folder_pattern: args
            .get("folder_pattern")
            .and_then(Value::as_str)
            .unwrap_or("{year}/{month}")
            .to_string(),
        rename: flag(args, "rename", true),
        include_videos: flag(args, "include_videos", true),
        skip_duplicates: flag(args, "skip_duplicates", true),
        approximate_dates: flag(args, "approximate_dates", true),
    };
    let plan = media::build_plan(&scan, media::new_id("plan"), &options);
    media::save(&media::plan_path(&plan.id), &plan)?;
    let mut summary = media::plan_summary(&plan);
    summary["next"] = json!(
        "Show this to the person. plan_show lists entries, plan_update changes them, \
         plan_run uploads once they agree."
    );
    Ok(summary)
}

fn plan_show(args: &Value) -> Result<Value, String> {
    let plan: Plan = media::load(&media::plan_path(&string(args, "plan_id")?))?;
    let filter = args.get("filter").and_then(Value::as_str).unwrap_or("upload");
    let folder = args.get("source_folder").and_then(Value::as_str).map(PathBuf::from);
    let (offset, limit) = page(args, 100);
    let matches = |entry: &media::PlanEntry| -> bool {
        if folder.as_ref().is_some_and(|folder| !entry.source.starts_with(folder)) {
            return false;
        }
        match filter {
            "all" => true,
            "upload" => !entry.skip,
            "skipped" => entry.skip,
            "duplicates" => entry.skip_reason.as_deref().is_some_and(|r| r.starts_with("duplicate")),
            "uncertain_date" => {
                !entry.skip
                    && matches!(entry.date_source.as_deref(), None | Some("file-time") | Some("folder"))
            }
            "fix_date" => !entry.skip && entry.fix_date,
            "failed" => entry.status == Status::Failed,
            "pending" => !entry.skip && entry.status == Status::Pending,
            "done" => matches!(entry.status, Status::Done | Status::Exists),
            _ => true,
        }
    };
    let selected: Vec<&media::PlanEntry> = plan.entries.iter().filter(|e| matches(e)).collect();
    let items: Vec<Value> = selected
        .iter()
        .skip(offset)
        .take(limit)
        .map(|entry| {
            let mut out = json!({ "source": entry.source, "kind": entry.kind });
            if entry.skip {
                out["skip"] = json!(entry.skip_reason);
            } else {
                out["dest"] = json!(entry.dest);
            }
            out["taken"] = json!(entry.taken);
            out["date_source"] = json!(entry.date_source);
            if entry.fix_date {
                out["write_date"] = json!(true);
            }
            if let Some(description) = &entry.description {
                out["description"] = json!(description);
            }
            if !entry.tags.is_empty() {
                out["tags"] = json!(entry.tags);
            }
            if entry.status != Status::Pending {
                out["status"] = json!(entry.status);
            }
            if let Some(err) = &entry.error {
                out["error"] = json!(err);
            }
            out
        })
        .collect();
    Ok(json!({
        "plan_id": plan.id, "filter": filter, "total": selected.len(), "offset": offset, "entries": items
    }))
}

/// Change entries of a plan: one by `source`, or every entry under
/// `source_folder`.
fn plan_update(args: &Value) -> Result<Value, String> {
    let id = string(args, "plan_id")?;
    let mut plan: Plan = media::load(&media::plan_path(&id))?;
    let changes = args.get("changes").and_then(Value::as_array).ok_or("changes: a list")?;
    let mut changed = 0usize;
    for change in changes {
        let one = change.get("source").and_then(Value::as_str).map(PathBuf::from);
        let folder = change.get("source_folder").and_then(Value::as_str).map(PathBuf::from);
        if one.is_none() && folder.is_none() {
            return Err("Each change needs source or source_folder".into());
        }
        let description = change.get("description").and_then(Value::as_str);
        let tags: Option<Vec<String>> = change.get("tags").and_then(Value::as_array).map(|tags| {
            tags.iter().filter_map(Value::as_str).map(|t| t.trim().to_string()).collect()
        });
        cloud::check_metadata(description, tags.as_deref())?;
        let taken = match change.get("taken").and_then(Value::as_str) {
            Some(text) => Some(media::Taken::parse(text).ok_or_else(|| format!("Not a date: {text}"))?),
            None => None,
        };
        let dest = match change.get("dest").and_then(Value::as_str) {
            Some(dest) => {
                if one.is_none() {
                    return Err("dest can only be set for one source".into());
                }
                let dest = PathBuf::from(dest);
                if !cloud::is_remote(&dest) || cloud::is_root(&dest) {
                    return Err(format!("dest must be a full MEGA file path: {}", dest.display()));
                }
                Some(dest)
            }
            None => None,
        };
        let skip = change.get("skip").and_then(Value::as_bool);
        let mut hit = false;
        for entry in plan.entries.iter_mut() {
            let selected = one.as_ref().is_some_and(|path| &entry.source == path)
                || folder.as_ref().is_some_and(|dir| entry.source.starts_with(dir));
            if !selected {
                continue;
            }
            hit = true;
            changed += 1;
            if let Some(description) = description {
                entry.description = (!description.trim().is_empty()).then(|| description.trim().to_string());
            }
            if let Some(tags) = &tags {
                entry.tags = tags.clone();
            }
            if let Some(taken) = taken {
                entry.taken = Some(taken.text());
                entry.date_source = Some("agent".into());
                entry.fix_date = entry.kind == media::MediaKind::Image && taken.month.is_some();
                let name = media::file_name_for(&entry.source, Some(taken), plan.rename);
                entry.dest = plan.dest_root.join(media::folder_for(&plan.folder_pattern, Some(taken))).join(name);
            }
            if let Some(dest) = &dest {
                entry.dest = dest.clone();
            }
            if let Some(skip) = skip {
                if !skip && entry.kind == media::MediaKind::Other {
                    return Err(format!("{} is not a photo or video", entry.source.display()));
                }
                entry.skip = skip;
                entry.skip_reason = skip.then(|| "skipped by request".to_string());
            }
            if entry.status == Status::Failed {
                entry.status = Status::Pending;
            }
        }
        if !hit {
            return Err(format!(
                "No plan entry for {}",
                one.or(folder).unwrap_or_default().display()
            ));
        }
    }
    // Two files must not end up at the same place.
    let mut seen = std::collections::HashSet::new();
    for entry in plan.entries.iter().filter(|e| !e.skip) {
        if !seen.insert(&entry.dest) {
            return Err(format!(
                "Two files would go to {}: change dest for one of them. Nothing was saved.",
                entry.dest.display()
            ));
        }
    }
    media::save(&media::plan_path(&id), &plan)?;
    Ok(json!({ "plan_id": id, "entries_changed": changed, "summary": media::plan_summary(&plan) }))
}

// ---------------------------------------------------------------------------
// Arguments

fn string(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("Missing {key}"))
}

fn flag(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn page(args: &Value, max: usize) -> (usize, usize) {
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(max as u64) as usize;
    (offset, limit.clamp(1, max))
}

fn local_path(args: &Value, key: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(string(args, key)?);
    if cloud::is_remote(&path) || !path.is_absolute() {
        return Err(format!("{key} must be an absolute local path"));
    }
    Ok(path)
}

fn mega_path(args: &Value, key: &str) -> Result<PathBuf, String> {
    let text = string(args, key)?;
    let path = PathBuf::from(text.trim_end_matches('/'));
    let path = if path.as_os_str().is_empty() { cloud::root() } else { path };
    if !cloud::is_remote(&path) {
        return Err(format!("{key} must be a MEGA path starting with mega:, such as mega:/Photos"));
    }
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(format!("{key} must not contain .."));
    }
    Ok(path)
}

fn paths(args: &Value, key: &str) -> Result<Vec<PathBuf>, String> {
    let list = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{key}: a list of paths"))?;
    let paths: Vec<PathBuf> = list.iter().filter_map(Value::as_str).map(PathBuf::from).collect();
    if paths.is_empty() {
        return Err(format!("{key} is empty"));
    }
    Ok(paths)
}

fn text_result(value: &Value, error: bool) -> Value {
    let text = match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": error })
}

// ---------------------------------------------------------------------------
// Tool list

fn tools() -> Value {
    let path_prop = |what: &str| json!({ "type": "string", "description": what });
    let paths_prop = |what: &str| json!({ "type": "array", "items": { "type": "string" }, "description": what });
    let page_props = json!({
        "offset": { "type": "integer", "minimum": 0 },
        "limit": { "type": "integer", "minimum": 1 }
    });
    let tool = |name: &str, description: &str, properties: Value, required: &[&str], read_only: bool| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required },
            "annotations": { "readOnlyHint": read_only, "destructiveHint": false, "openWorldHint": !read_only },
        })
    };
    let with_page = |mut props: Value| {
        for (key, value) in page_props.as_object().unwrap() {
            props[key] = value.clone();
        }
        props
    };
    json!([
        tool("status", "MEGA connection and free space, whether exiv2 is installed, and running jobs.",
            json!({}), &[], true),
        tool("list_local", "List a local folder (read only).",
            with_page(json!({ "path": path_prop("Absolute local folder") })), &["path"], true),
        tool("list_mega", "List a MEGA folder with sizes, descriptions and tags. Paths look like mega:/Photos; mega: is the Cloud Drive.",
            with_page(json!({ "path": path_prop("MEGA folder, e.g. mega:/Photos") })), &["path"], true),
        tool("scan_media", "Start a job that scans a local folder of photos and videos (read only): dates from EXIF, video headers, file and folder names; cameras; exact duplicates by SHA-256. Its result is a summary with a scan_id for plan_import.",
            json!({ "path": path_prop("Absolute local folder") }), &["path"], true),
        tool("job_status", "Progress or result of a job (scan_media, plan_run, mega_upload).",
            json!({ "job_id": { "type": "string" } }), &["job_id"], true),
        tool("job_cancel", "Stop a job after the file in progress. plan_run can continue later.",
            json!({ "job_id": { "type": "string" } }), &["job_id"], false),
        tool("plan_import", "Make an import plan from a scan: where each photo and video goes on MEGA. Nothing is uploaded yet. Duplicates and non-media files are skipped; photos without an EXIF date get one written into the uploaded copy (originals are never changed).",
            json!({
                "scan_id": { "type": "string" },
                "dest": path_prop("MEGA folder to fill, e.g. mega:/Photos"),
                "folder_pattern": { "type": "string", "description": "Folders under dest, with {year} {month} {day}. Default {year}/{month}." },
                "rename": { "type": "boolean", "description": "Name files 2018-04-12_143502_IMG_1234.jpg. Default true." },
                "include_videos": { "type": "boolean", "description": "Default true." },
                "skip_duplicates": { "type": "boolean", "description": "Default true." },
                "approximate_dates": { "type": "boolean", "description": "When only year and month are known, write day 1 at noon into EXIF (XMP keeps the true precision). Default true." }
            }), &["scan_id", "dest"], false),
        tool("plan_show", "List plan entries, a page at a time.",
            with_page(json!({
                "plan_id": { "type": "string" },
                "filter": { "type": "string", "enum": ["upload", "all", "skipped", "duplicates", "uncertain_date", "fix_date", "pending", "done", "failed"], "description": "Default upload." },
                "source_folder": path_prop("Only entries under this local folder")
            })), &["plan_id"], true),
        tool("plan_update", "Change plan entries: one by source, or all under source_folder. Fields: description (MEGA description, also written into photo copies), tags (at most 10, no commas), taken (2018-04-12T14:35:02, 2018-04-12 or 2018-04; moves the entry to that date's folder), dest (full MEGA file path, one source only), skip.",
            json!({
                "plan_id": { "type": "string" },
                "changes": { "type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string" },
                        "source_folder": { "type": "string" },
                        "description": { "type": "string" },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "taken": { "type": "string" },
                        "dest": { "type": "string" },
                        "skip": { "type": "boolean" }
                    }
                }}
            }), &["plan_id", "changes"], false),
        tool("plan_run", "Start the upload job for a plan. Run it only after the person agreed to the plan. Running it again continues: uploaded files are skipped, failed ones retried.",
            json!({ "plan_id": { "type": "string" } }), &["plan_id"], false),
        tool("preview_image", "A small JPEG of a local or MEGA photo, to look at it (for descriptions and tags).",
            json!({ "path": path_prop("Absolute local path or mega: path"), "max_size": { "type": "integer", "description": "Longest side in pixels, default 768" } }), &["path"], true),
        tool("mega_mkdir", "Make a MEGA folder and any missing folders above it.",
            json!({ "path": path_prop("e.g. mega:/Photos/2018") }), &["path"], false),
        tool("mega_upload", "Start a job uploading local files or folders into a MEGA folder. Names already there are skipped.",
            json!({ "sources": paths_prop("Absolute local paths"), "into": path_prop("MEGA folder") }), &["sources", "into"], false),
        tool("mega_move", "Move MEGA items into another MEGA folder (made if missing). At most 500 per call.",
            json!({ "paths": paths_prop("MEGA paths"), "into": path_prop("MEGA folder") }), &["paths", "into"], false),
        tool("mega_rename", "Rename a MEGA item. Its description and tags are kept.",
            json!({ "path": path_prop("MEGA path"), "new_name": { "type": "string" } }), &["path", "new_name"], false),
        tool("mega_trash", "Move MEGA items to MEGA's Rubbish Bin, where the person can restore them. There is no permanent delete. At most 500 per call.",
            json!({ "paths": paths_prop("MEGA paths") }), &["paths"], false),
        tool("mega_set_metadata", "Set MEGA descriptions and tags (shown in MEGA's apps) on up to 250 items per call. An empty description or tag list removes it.",
            json!({ "items": { "type": "array", "items": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "description": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["path"]
            }}}), &["items"], false)
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(server: &mut Server, method: &str, params: Value) -> Value {
        server
            .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .unwrap()
    }

    #[test]
    fn handshake_and_tool_list() {
        let mut server = Server::default();
        let init = call(&mut server, "initialize", json!({ "protocolVersion": "2025-03-26" }));
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "beefile");
        assert!(server.handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());
        let list = call(&mut server, "tools/list", json!({}));
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"plan_run") && names.contains(&"mega_trash"));
        // No tool deletes for good, and none writes local files.
        assert!(!names.iter().any(|name| name.contains("delete") || name.contains("download")));
        let unknown = call(&mut server, "nope", json!({}));
        assert_eq!(unknown["error"]["code"], -32601);
    }

    #[test]
    fn paths_are_checked() {
        assert!(mega_path(&json!({ "p": "mega:/Photos/" }), "p").is_ok());
        assert_eq!(mega_path(&json!({ "p": "mega:" }), "p").unwrap(), cloud::root());
        assert!(mega_path(&json!({ "p": "/home" }), "p").is_err());
        assert!(mega_path(&json!({ "p": "mega:/a/../b" }), "p").is_err());
        assert!(local_path(&json!({ "p": "relative/dir" }), "p").is_err());
        assert!(local_path(&json!({ "p": "mega:/x" }), "p").is_err());
    }

    #[test]
    fn scan_plan_and_update_without_mega() {
        let dir = std::env::temp_dir().join(format!("beefile-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("2012-06-23 Feest")).unwrap();
        std::fs::write(dir.join("2012-06-23 Feest/a.jpg"), b"one").unwrap();
        std::fs::write(dir.join("2012-06-23 Feest/b.jpg"), b"two").unwrap();
        let mut server = Server::default();
        let started = call(&mut server, "tools/call", json!({ "name": "scan_media", "arguments": { "path": dir } }));
        let text = started["result"]["content"][0]["text"].as_str().unwrap().to_string();
        let job: Value = serde_json::from_str(&text).unwrap();
        let job_id = job["job_id"].as_str().unwrap().to_string();
        let mut status = Value::Null;
        for _ in 0..100 {
            let reply = call(&mut server, "tools/call", json!({ "name": "job_status", "arguments": { "job_id": job_id } }));
            status = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            if status["state"] != "running" {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(status["state"], "done", "{status}");
        let scan_id = status["result"]["scan_id"].as_str().unwrap().to_string();

        let plan = plan_import(&json!({ "scan_id": scan_id, "dest": "mega:/Photos" })).unwrap();
        let plan_id = plan["plan_id"].as_str().unwrap().to_string();
        assert_eq!(plan["to_upload"]["files"], 2);
        let updated = plan_update(&json!({
            "plan_id": plan_id,
            "changes": [{ "source_folder": dir.join("2012-06-23 Feest"), "tags": ["feest", "familie"], "description": "Samenwoonfeest" }]
        }))
        .unwrap();
        assert_eq!(updated["entries_changed"], 2);
        let shown = plan_show(&json!({ "plan_id": plan_id })).unwrap();
        let entry = &shown["entries"][0];
        assert_eq!(entry["tags"], json!(["feest", "familie"]));
        assert!(entry["dest"].as_str().unwrap().starts_with("mega:/Photos/2012/06/2012-06-23_"));
        // A comma inside a tag is refused, and nothing is saved.
        assert!(plan_update(&json!({ "plan_id": plan_id, "changes": [{ "source_folder": dir, "tags": ["a,b"] }] })).is_err());

        let _ = std::fs::remove_file(media::plan_path(&plan_id));
        let _ = std::fs::remove_file(media::scan_path(&scan_id));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
