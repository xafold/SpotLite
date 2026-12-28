//! SpotLite's helper processes, which do all the work: `spotlite search-service` answers the panel (a JSON request per line
//! in, the reply on a line out with the request's id; lines without an id are events), and `spotlite index-service` keeps
//! the index current (commands in, events out) and exits when it's done. Both protocols are DigUp's.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

type EventSink = Arc<dyn Fn(Value) + Send + Sync>;

/// How a helper is started.
#[derive(Clone)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Where its standard error goes (llama.cpp and the helper write their warnings there).
    pub log: Option<PathBuf>,
    /// Work in the background (indexing, the download): below the person's own programs for the processor.
    pub background: bool,
}

impl Launch {
    fn spawn(&self) -> Result<(Child, ChildStdin, ChildStdout), String> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(match self.log.as_ref().and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok()) {
                Some(file) => Stdio::from(file),
                None => Stdio::null(),
            });
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW (no console flashes up), and BELOW_NORMAL_PRIORITY_CLASS for background work.
            command.creation_flags(0x0800_0000 | if self.background { 0x0000_4000 } else { 0 });
        }
        #[cfg(unix)]
        if self.background {
            use std::os::unix::process::CommandExt;
            // SAFETY: nice() only changes the new process's own priority, between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    libc::nice(10);
                    Ok(())
                });
            }
        }
        let mut child = command.spawn().map_err(|error| format!("can't start {}: {error}", self.program.display()))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        Ok((child, stdin, stdout))
    }
}

/// Asks the process to stop (`farewell` on stdin, then stdin closed), and ends it if it hasn't within two seconds.
fn stop(mut child: Child, mut stdin: ChildStdin, farewell: &str) {
    let _ = writeln!(stdin, "{farewell}").and_then(|_| stdin.flush());
    drop(stdin);
    for _ in 0..40 {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// `spotlite search-service`: started on the first request, and again after it exited (it does when it has been idle a
/// while, which gives back all of its memory) or died.
pub struct SearchService {
    launch: Launch,
    running: Mutex<Option<Searching>>,
    next_id: AtomicU64,
    on_event: EventSink,
    /// The last "folders" request: a service started again gets it first, so it never searches with launch-time folders.
    folders: Mutex<Option<Value>>,
}

struct Searching {
    child: Child,
    stdin: ChildStdin,
    /// Replies still to come, by request id. Each process has its own, so one that dies fails only its own requests.
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
}

impl SearchService {
    pub fn new(launch: Launch, on_event: impl Fn(Value) + Send + Sync + 'static) -> SearchService {
        SearchService { launch, running: Mutex::new(None), next_id: AtomicU64::new(1), on_event: Arc::new(on_event),
                        folders: Mutex::new(None) }
    }

    /// Sends a request and waits for its reply. A service that exited as the request went out (it was idle) is started
    /// again and asked once more.
    pub async fn ask(&self, request: Value) -> Result<Value, String> {
        if request["op"] == "folders" {
            *self.folders.lock().unwrap() = Some(request.clone());
        }
        let reply = match self.ask_once(request.clone()).await {
            Ok(reply) => reply,
            Err(_) => self.ask_once(request).await?,
        };
        match reply.get("ok") {
            Some(Value::Bool(false)) => Err(reply["error"].as_str().unwrap_or("the helper failed").to_string()),
            _ => Ok(reply),
        }
    }

    async fn ask_once(&self, mut request: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        request["id"] = json!(id);
        let reply = self.send(id, &request)?;
        reply.await.map_err(|_| "SpotLite's helper stopped".to_string())
    }

    fn send(&self, id: u64, request: &Value) -> Result<oneshot::Receiver<Value>, String> {
        let mut running = self.running.lock().unwrap();
        if let Some(searching) = running.as_mut() {
            if !matches!(searching.child.try_wait(), Ok(None)) {
                *running = None;
            }
        }
        if running.is_none() {
            *running = Some(self.start()?);
        }
        let searching = running.as_mut().unwrap();
        let (sender, receiver) = oneshot::channel();
        searching.pending.lock().unwrap().insert(id, sender);
        if let Err(error) = writeln!(searching.stdin, "{request}").and_then(|_| searching.stdin.flush()) {
            searching.pending.lock().unwrap().remove(&id);
            *running = None;
            return Err(format!("SpotLite's helper isn't answering: {error}"));
        }
        Ok(receiver)
    }

    fn start(&self) -> Result<Searching, String> {
        let (child, mut stdin, stdout) = self.launch.spawn()?;
        if let Some(mut folders) = self.folders.lock().unwrap().clone() {
            folders["id"] = json!(0);   // nobody waits for its reply
            let _ = writeln!(stdin, "{folders}");
        }
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
        let (replies, on_event) = (pending.clone(), self.on_event.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
                match message.get("id").and_then(Value::as_u64) {
                    Some(id) => {
                        if let Some(sender) = replies.lock().unwrap().remove(&id) {
                            let _ = sender.send(message);
                        }
                    }
                    None => on_event(message),
                }
            }
            // Gone: its waiting requests fail (their senders drop here), and the next request starts another.
            replies.lock().unwrap().clear();
            on_event(json!({"event": "exit"}));
        });
        Ok(Searching { child, stdin, pending })
    }

    pub fn stop(&self) {
        if let Some(searching) = self.running.lock().unwrap().take() {
            stop(searching.child, searching.stdin, &json!({"op": "quit"}).to_string());
        }
    }
}

/// `spotlite index-service`: syncs the index with the folders, indexes what's new, and exits once it's done. `run` starts
/// it, asks the running one to sync again, or, when the folders changed (another launch), starts it over with them.
/// Its last event is {"event": "exit"}, with "crashed": true when it ended by itself in the middle of its work.
pub struct IndexService {
    running: Arc<Mutex<Option<(Child, ChildStdin, Vec<String>)>>>,
    on_event: EventSink,
}

/// How the helper ends when it isn't a crash: done, a problem it told about, or a file it stopped on (the watchdog).
const EXPECTED_EXITS: [i32; 3] = [0, 1, 75];

impl IndexService {
    pub fn new(on_event: impl Fn(Value) + Send + Sync + 'static) -> IndexService {
        IndexService { running: Arc::default(), on_event: Arc::new(on_event) }
    }

    pub fn run(&self, launch: &Launch) -> Result<(), String> {
        let mut running = self.running.lock().unwrap();
        if let Some((child, stdin, args)) = running.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                if *args == launch.args {
                    return writeln!(stdin, "sync").and_then(|_| stdin.flush()).map_err(|error| error.to_string());
                }
                let (child, stdin, _) = running.take().unwrap();
                stop(child, stdin, "stop");
            }
        }
        let (child, stdin, stdout) = launch.spawn()?;
        let (id, on_event, processes) = (child.id(), self.on_event.clone(), self.running.clone());
        *running = Some((child, stdin, launch.args.clone()));
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                // Its own goodbye waits for how the process ended.
                if let Some(event) = serde_json::from_str::<Value>(&line).ok().filter(|event| event["event"] != "exit") {
                    on_event(event);
                }
            }
            // Still ours: it ended by itself (one that was stopped has been taken out).
            let status = processes.lock().unwrap().as_mut().filter(|(child, ..)| child.id() == id)
                .and_then(|(child, ..)| child.wait().ok());
            let crashed = status.is_some_and(|status| !status.code().is_some_and(|code| EXPECTED_EXITS.contains(&code)));
            on_event(json!({"event": "exit", "crashed": crashed}));
        });
        Ok(())
    }

    pub fn stop(&self) {
        if let Some((child, stdin, _)) = self.running.lock().unwrap().take() {
            stop(child, stdin, "stop");
        }
    }
}

/// `spotlite download-model`: the model files, from the Hugging Face cache or downloaded with resume, each checked. One at
/// a time; `run` again while it runs does nothing. Its events ("progress", "done", "error"…) go to `on_event`.
pub struct ModelDownload {
    running: Mutex<Option<Child>>,
    on_event: EventSink,
}

impl ModelDownload {
    pub fn new(on_event: impl Fn(Value) + Send + Sync + 'static) -> ModelDownload {
        ModelDownload { running: Mutex::new(None), on_event: Arc::new(on_event) }
    }

    pub fn run(&self, launch: &Launch) -> Result<(), String> {
        let mut running = self.running.lock().unwrap();
        if let Some(child) = running.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return Ok(());
            }
        }
        let (child, stdin, stdout) = launch.spawn()?;
        drop(stdin);
        let on_event = self.on_event.clone();
        std::thread::spawn(move || {
            let mut ended = false;
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(event) = serde_json::from_str::<Value>(&line) {
                    ended |= event["event"] == "done" || event["event"] == "error";
                    on_event(event);
                }
            }
            if !ended {
                on_event(json!({"event": "error", "message": "the download stopped"}));
            }
        });
        *running = Some(child);
        Ok(())
    }

    pub fn stop(&self) {
        if let Some(mut child) = self.running.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The events of a helper that is this shell script.
    fn events(script: &str) -> Vec<Value> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let service = IndexService::new(move |event| { let _ = sender.lock().unwrap().send(event); });
        let launch = Launch { program: "/bin/sh".into(), args: vec!["-c".into(), script.into()], env: vec![], log: None,
                              background: false };
        service.run(&launch).unwrap();
        let mut seen = vec![];
        while let Ok(event) = receiver.recv_timeout(Duration::from_secs(5)) {
            let last = event["event"] == "exit";
            seen.push(event);
            if last {
                break;
            }
        }
        seen
    }

    #[test]
    fn tells_a_crash_from_the_end() {
        let done = events(r#"echo '{"event":"idle"}'; echo '{"event":"exit"}'"#);
        assert_eq!(done, [json!({"event": "idle"}), json!({"event": "exit", "crashed": false})]);
        assert_eq!(events("kill -SEGV $$"), [json!({"event": "exit", "crashed": true})]);
        assert_eq!(events("exit 75"), [json!({"event": "exit", "crashed": false})]);
    }
}
