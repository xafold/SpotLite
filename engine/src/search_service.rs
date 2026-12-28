//! `spotlite search-service`: the searcher as a process for the shell. It keeps the index open and the query encoder warm,
//! so a search while typing costs milliseconds, not a process start.
//!
//! Protocol: one JSON request per line on stdin, one JSON response per line on stdout, carrying the request's `id`.
//!   {"op":"search","q":…,"code":bool,"kinds":[…],"limit":n,"meaning":bool,"prefix_last":bool}
//!       → {"hits":[…], "strong":n, "meaning":bool, "ms":{"embed":…,"search":…}}
//!   {"op":"embed_ahead","q":…,"code":bool}   → {"ok":true}: embeds and caches what's typed so far
//!   {"op":"text","segment":id,"code":bool}    → {"text":…}: the part of a file a hit points at, for the preview
//!   {"op":"render","path":…,"kind":"pdf|video|image","loc":n,"pixels":n} → {"image":path}: a JPEG for a preview or a
//!                                               thumbnail, made beside the requests (typing never waits on one)
//!   {"op":"reload"}                           → {"ok":true,"vectors":n,"code_vectors":n}
//!   {"op":"folders","roots":[…],"skipped":[…],"types":[…],"code_roots":[…],"code_skipped":[…]} → {"ok":true}
//!   {"op":"prewarm"}                          → {"ok":true}: starts the encoder and loads the vectors
//!   {"op":"status"}                           → {"encoder":"stopped|starting|ready|unavailable","vectors":n,…}
//!   {"op":"quit"}                             → {"ok":true}, then exit
//! What needs the encoder (embed_ahead, prewarm, a search by meaning) is done on a thread of its own, in order, so a
//! search by words is answered at once while the model starts or embeds; replies can come out of order.
//! The encoder exits after `--encoder-idle` seconds without a query and the vectors are released; keyword search keeps
//! working and the next query brings both back.
use crate::embed::Embedder;
use crate::emit;
use crate::error::Result;
use crate::extract;
use crate::model::{self, FileKind, IndexOptions};
use crate::paths;
use crate::rules;
use crate::search::{self, Searcher};
use crate::store::{self, Store};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

struct State {
    directory: PathBuf,
    searcher: Searcher,
    code_searcher: Option<Searcher>,
    roots: Vec<String>,
    skipped: Vec<String>,
    types: BTreeSet<String>,
    code_roots: Vec<String>,
    code_skipped: Vec<String>,
    warned_about_source: bool,
}

/// The query encoder and the vectors it made, apart from `State`: starting it and embedding take a while.
struct Encoder {
    directory: PathBuf,
    embedder: Option<Embedder>,
    state: Arc<Mutex<&'static str>>,
    cache: HashMap<String, Vec<f32>>,
    /// When it couldn't start, and whether that was because the model isn't there (yet).
    failed: Option<(Instant, bool)>,
}

pub struct Options {
    pub index: PathBuf,
    pub roots: Vec<String>,
    pub skipped: Vec<String>,
    pub types: BTreeSet<String>,
    pub code_roots: Vec<String>,
    pub code_skipped: Vec<String>,
    pub idle_seconds: f64,
}

pub fn serve(options: Options) -> Result<i32> {
    let store = Store::open(&options.index, store::MAIN_FILE)?;
    let previews = options.index.join("previews");
    let _ = std::fs::remove_dir_all(&previews);
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).recursive(true).create(&previews)?;
    let mut state = State {
        directory: options.index.clone(), searcher: Searcher::new(store, false)?, code_searcher: None,
        roots: options.roots, skipped: options.skipped, types: options.types, code_roots: options.code_roots,
        code_skipped: options.code_skipped, warned_about_source: false,
    };
    state.open_code()?;
    state.show_folders()?;
    emit(json!({"event": "ready", "index": options.index.display().to_string()}));
    let state = Arc::new(Mutex::new(state));
    let encoder_state = Arc::new(Mutex::new("stopped"));
    let encoder = Arc::new(Mutex::new(Encoder {
        directory: options.index.clone(), embedder: None, state: encoder_state.clone(), cache: HashMap::new(), failed: None,
    }));
    let last_used = Arc::new(Mutex::new(Instant::now()));
    {
        let (encoder, last_used) = (encoder.clone(), last_used.clone());
        let idle = Duration::from_secs_f64(options.idle_seconds);
        std::thread::spawn(move || idle_watch(encoder, last_used, idle));
    }
    let (to_encoder, waiting) = mpsc::channel::<(Value, String, Value)>();
    let encoding = {
        let (state, encoder) = (state.clone(), encoder.clone());
        std::thread::spawn(move || serve_encoder(waiting, state, encoder))
    };
    // Renders for previews: two at a time, beside the request loop, each made once per file version.
    let render_slots = Arc::new((Mutex::new(2usize), Condvar::new()));
    let rendered: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else { continue };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let op = request["op"].as_str().unwrap_or_default().to_string();
        if op == "quit" {
            emit(json!({"id": id, "ok": true}));
            return Ok(0);
        }
        if op != "status" && op != "reload" {   // those come by themselves, the rest from someone searching
            *last_used.lock().unwrap() = Instant::now();
        }
        let by_meaning = op == "search" && request["meaning"].as_bool().unwrap_or(true)
            && !request["q"].as_str().unwrap_or_default().is_empty();
        if by_meaning || op == "embed_ahead" || op == "prewarm" {
            let _ = to_encoder.send((id, op, request));
            continue;
        }
        if op == "render" {
            let (slots, rendered, previews) = (render_slots.clone(), rendered.clone(), previews.clone());
            std::thread::spawn(move || {
                // Waited for here, not in the request loop: a list of photos held up the next letter's search.
                {
                    let (count, freed) = &*slots;
                    let mut free = count.lock().unwrap();
                    while *free == 0 {
                        free = freed.wait(free).unwrap();
                    }
                    *free -= 1;
                }
                let mut reply = render(&request, &previews, &rendered)
                    .unwrap_or_else(|error| json!({"ok": false, "error": truncate(&error, 500)}));
                reply["id"] = id;
                emit(reply);
                let (count, freed) = &*slots;
                *count.lock().unwrap() += 1;
                freed.notify_one();
            });
            continue;
        }
        let mut reply = state.lock().unwrap().handle(&op, &request, None)
            .unwrap_or_else(|error| json!({"ok": false, "error": truncate(&error.to_string(), 500)}));
        if op == "status" {
            reply["encoder"] = (*encoder_state.lock().unwrap()).into();
        }
        reply["id"] = id;
        emit(reply);
    }
    // No more requests: what's waiting for the encoder is still answered.
    drop(to_encoder);
    let _ = encoding.join();
    Ok(0)
}

/// The requests that need the encoder, one after another.
fn serve_encoder(waiting: mpsc::Receiver<(Value, String, Value)>, state: Arc<Mutex<State>>, encoder: Arc<Mutex<Encoder>>) {
    /// A panic here would leave searches by meaning unanswered: the whole helper goes, and the shell starts another.
    struct EndWithThis;
    impl Drop for EndWithThis {
        fn drop(&mut self) {
            if std::thread::panicking() {
                std::process::exit(1);
            }
        }
    }
    let _guard = EndWithThis;
    let mut queue: VecDeque<(Value, String, Value)> = VecDeque::new();
    loop {
        if queue.is_empty() {
            let Ok(next) = waiting.recv() else { return };
            queue.push_back(next);
        }
        queue.extend(waiting.try_iter());
        let (id, op, request) = queue.pop_front().unwrap();
        // Typed on since: a query half as long isn't worth embedding any more.
        if op == "embed_ahead" && queue.iter().any(|(_, op, _)| op != "prewarm") {
            emit(json!({"id": id, "ok": true}));
            continue;
        }
        let (text, code) = (request["q"].as_str().unwrap_or_default(), request["code"].as_bool().unwrap_or(false));
        let vector = {
            let mut encoder = encoder.lock().unwrap();
            if op == "prewarm" {
                encoder.running();
                None
            } else {
                encoder.vector(text, code)
            }
        };
        let mut reply = if op == "embed_ahead" { json!({"ok": true}) } else {
            state.lock().unwrap().handle(&op, &request, vector)
                .unwrap_or_else(|error| json!({"ok": false, "error": truncate(&error.to_string(), 500)}))
        };
        if op == "prewarm" {
            reply["encoder"] = (*encoder.lock().unwrap().state.lock().unwrap()).into();
        }
        reply["id"] = id;
        emit(reply);
    }
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
}

impl State {
    fn open_code(&mut self) -> Result<()> {
        if self.code_roots.is_empty() && !self.directory.join(store::CODE_FILE).exists() {
            return Ok(());
        }
        self.code_searcher = Some(Searcher::new(Store::open(&self.directory, store::CODE_FILE)?, false)?);
        Ok(())
    }

    /// Tells the searchers which files are searched: under the folders chosen now, and there.
    fn show_folders(&mut self) -> Result<()> {
        self.searcher.only_existing = true;
        let (roots, skipped, types) = (self.roots.clone(), self.skipped.clone(), self.types.clone());
        self.searcher.show(Some(Box::new(move |path| {
            (roots.is_empty() || rules::is_searched(path, &roots, &skipped)) && !types.contains(&paths::extension(path))
        })))?;
        if let Some(code) = self.code_searcher.as_mut() {
            code.only_existing = true;
            let (roots, skipped) = (self.code_roots.clone(), self.code_skipped.clone());
            code.show(Some(Box::new(move |path| rules::is_searched(path, &roots, &skipped))))?;
        }
        Ok(())
    }

    /// `vector`: the query's, for a search by meaning (None: the encoder can't run, or it's a search by words).
    fn handle(&mut self, op: &str, request: &Value, mut vector: Option<Vec<f32>>) -> Result<Value> {
        match op {
            "search" => {
                let text = request["q"].as_str().unwrap_or_default();
                let code = request["code"].as_bool().unwrap_or(false);
                let kinds: Option<BTreeSet<FileKind>> = strings(&request["kinds"])
                    .map(|kinds| kinds.iter().filter_map(|k| FileKind::parse(k)).collect());
                let limit = request["limit"].as_u64().unwrap_or(40) as usize;
                let prefix_last = request["prefix_last"].as_bool().unwrap_or(false);
                let started = Instant::now();
                let mut warning = None;
                if vector.is_some() {
                    // Vectors from another model or runtime must never meet: keyword-only then, and say so once.
                    let searcher = if code { self.code_searcher.as_ref() } else { Some(&self.searcher) };
                    if let Some(indexed) = searcher.and_then(|s| s.vector_source.clone()) {
                        if indexed != crate::embed::vector_source() {
                            vector = None;
                            if !self.warned_about_source {
                                warning = Some(format!("meaning search is off: the index was built with {indexed}, \
                                                        the encoder is {}", crate::embed::vector_source()));
                                self.warned_about_source = true;
                            }
                        }
                    }
                }
                let hits = if code {
                    let Some(searcher) = self.code_searcher.as_mut() else {
                        return Ok(json!({"hits": [], "strong": 0, "meaning": false}));
                    };
                    searcher.search(text, vector.as_deref(), None, limit, 2.0, None, prefix_last)?
                } else {
                    self.searcher.search(text, vector.as_deref(), kinds.as_ref(), limit, 2.0, None, prefix_last)?
                };
                let mut reply = json!({
                    "hits": hits.iter().map(search::Hit::json).collect::<Vec<_>>(),
                    "strong": search::strong_count(&hits, 0.5), "meaning": vector.is_some(),
                    "ms": {"search": started.elapsed().as_millis() as u64},
                });
                if let Some(warning) = warning {
                    reply["warning"] = warning.into();
                }
                Ok(reply)
            }
            "text" => {
                let segment = request["segment"].as_i64().ok_or("which segment?")?;
                let searcher = if request["code"].as_bool().unwrap_or(false) { self.code_searcher.as_ref() } else {
                    Some(&self.searcher)
                };
                let text = match searcher {
                    Some(searcher) => searcher.text_of_segment(segment)?,
                    None => None,
                };
                Ok(json!({"text": text}))
            }
            "reload" => {
                let loaded = self.searcher.vectors_loaded;
                if loaded { self.searcher.reload()? } else { self.searcher = Searcher::new(Store::open(&self.directory, store::MAIN_FILE)?, false)? }
                match self.code_searcher.as_mut() {
                    Some(code) if code.vectors_loaded => code.reload()?,
                    _ => self.open_code()?,
                }
                self.show_folders()?;
                Ok(json!({"ok": true, "vectors": self.searcher.vector_count(),
                          "code_vectors": self.code_searcher.as_ref().map_or(0, |c| c.vector_count())}))
            }
            "folders" => {
                if let Some(value) = strings(&request["roots"]) {
                    self.roots = value.iter().map(|p| paths::folder_path(p)).collect();
                }
                if let Some(value) = strings(&request["skipped"]) {
                    self.skipped = value.iter().map(|p| paths::folder_path(p)).collect();
                }
                if let Some(value) = strings(&request["types"]) {
                    self.types = IndexOptions::extensions(&value.join(","));
                }
                if let Some(value) = strings(&request["code_roots"]) {
                    self.code_roots = value.iter().map(|p| paths::folder_path(p)).collect();
                }
                if let Some(value) = strings(&request["code_skipped"]) {
                    self.code_skipped = value.iter().map(|p| paths::folder_path(p)).collect();
                }
                if self.code_searcher.is_none() {
                    self.open_code()?;
                }
                self.show_folders()?;
                Ok(json!({"ok": true}))
            }
            "prewarm" => {
                if !self.searcher.vectors_loaded {
                    self.searcher.reload()?;
                }
                Ok(json!({"ok": true, "vectors": self.searcher.vector_count()}))
            }
            "status" => Ok(json!({
                "vectors": if self.searcher.vectors_loaded { self.searcher.vector_count() } else { 0 },
                "code_vectors": self.code_searcher.as_ref().filter(|c| c.vectors_loaded).map_or(0, |c| c.vector_count()),
                "index": self.searcher.store.file.display().to_string(),
            })),
            other => Err(format!("unknown op {other}").into()),
        }
    }
}

impl Encoder {
    /// The query's vector (cached), or None when the encoder can't run: keyword results still work.
    fn vector(&mut self, text: &str, code: bool) -> Option<Vec<f32>> {
        let key = format!("{}{text}", if code { "code\0" } else { "" });
        if let Some(cached) = self.cache.get(&key) {
            return Some(cached.clone());
        }
        let prompt = if code { model::code_query_prompt(text) } else { model::query_prompt(text) };
        let embedder = self.running()?;
        match embedder.embed_texts(&[prompt]) {
            Ok(mut vectors) => {
                let vector = vectors.pop()?;
                if self.cache.len() > 256 {
                    self.cache.clear();
                }
                self.cache.insert(key, vector.clone());
                Some(vector)
            }
            Err(error) => {
                eprintln!("encoder: {error}");
                self.stop();   // the next query starts a new one
                None
            }
        }
    }

    fn running(&mut self) -> Option<&mut Embedder> {
        if self.embedder.is_none() {
            // Not tried for every letter; but once the model has arrived, or after a while (the memory was full).
            if let Some((when, no_model)) = self.failed {
                let there = no_model && crate::embed::locate_models().is_ok();
                if !there && when.elapsed() < Duration::from_secs(30) {
                    return None;
                }
            }
            self.set_state("starting");
            emit(json!({"event": "encoder", "state": "starting"}));
            let started = Instant::now();
            match Embedder::open(true, Some(&self.directory.join("worker-query.log"))) {
                Ok(embedder) => {
                    self.embedder = Some(embedder);
                    self.failed = None;
                    self.set_state("ready");
                    emit(json!({"event": "encoder", "state": "ready",
                                "seconds": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                                "source": crate::embed::vector_source()}));
                }
                Err(error) => {
                    self.failed = Some((Instant::now(), crate::embed::locate_models().is_err()));
                    self.set_state("unavailable");
                    emit(json!({"event": "encoder", "state": "unavailable", "error": truncate(&error, 300)}));
                    return None;
                }
            }
        }
        self.embedder.as_mut()
    }

    fn set_state(&self, state: &'static str) {
        *self.state.lock().unwrap() = state;
    }

    fn stop(&mut self) {
        self.embedder = None;
        self.cache.clear();
        self.set_state("stopped");
    }
}

/// After `idle` with nobody searching the whole service exits: the model and the vectors go, and so does what the GPU driver
/// keeps for the process once it has used the GPU (~290 MB with NVIDIA's Vulkan driver, which freeing the model leaves
/// behind). The shell starts it again on its next request, in about 50 ms; keyword search answers at once and the
/// encoder warms up beside it.
fn idle_watch(encoder: Arc<Mutex<Encoder>>, last_used: Arc<Mutex<Instant>>, idle: Duration) {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if last_used.lock().unwrap().elapsed() > idle {
            encoder.lock().unwrap().stop();
            emit(json!({"event": "encoder", "state": "stopped", "reason": "idle"}));
            std::process::exit(0);
        }
    }
}

/// A JPEG for a preview or a thumbnail: a PDF's page, a video's frame at a moment, or a picture a web view can't show.
fn render(request: &Value, previews: &Path, rendered: &Mutex<HashMap<String, String>>) -> std::result::Result<Value, String> {
    let path = request["path"].as_str().ok_or("which file?")?;
    let kind = request["kind"].as_str().unwrap_or("image");
    let loc = request["loc"].as_f64();
    let pixels = request["pixels"].as_u64().unwrap_or(1024).clamp(32, 2048) as usize;
    let modified = crate::crawler::file_info(path).map_or(0.0, |info| info.2);
    let key = format!("{path}|{modified}|{kind}|{}|{pixels}", loc.unwrap_or(-1.0));
    if let Some(done) = rendered.lock().unwrap().get(&key).filter(|done| Path::new(done).exists()) {
        return Ok(json!({"image": done}));
    }
    let out = previews.join(format!("{}.jpg", extract::unique_name()));
    match kind {
        "pdf" => {
            let page = crate::pdf::render_page(path, loc.unwrap_or(1.0) as usize, pixels).map_err(|e| e.to_string())?;
            save_jpeg(page.width, page.height, page.pixels, &out)?;
        }
        "video" => extract::video_frame(path, loc.unwrap_or(0.0), pixels, &out).map_err(|e| e.to_string())?,
        _ => {
            let (image, _) = extract::decode(path, 0).map_err(|e| e.to_string())?;
            let image = extract::fit(image, pixels);
            save_jpeg(image.width() as usize, image.height() as usize, image.into_raw(), &out)?;
        }
    }
    let image = out.display().to_string();
    rendered.lock().unwrap().insert(key, image.clone());
    Ok(json!({"image": image}))
}

fn save_jpeg(width: usize, height: usize, pixels: Vec<u8>, out: &Path) -> std::result::Result<(), String> {
    let image = image::RgbImage::from_raw(width as u32, height as u32, pixels).ok_or("bad picture")?;
    let file = std::fs::File::create(out).map_err(|e| e.to_string())?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(file), 85)
        .encode_image(&image).map_err(|e| e.to_string())
}
