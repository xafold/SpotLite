//! Watching the chosen folders: a change anywhere in them asks the index helper to sync, two seconds after the last one
//! (a camera import or an unzip is a burst of events), or half a minute after the first when they don't stop (a log
//! being written, a long download). `notify` uses ReadDirectoryChangesW on Windows, inotify on Linux, FSEvents on a
//! Mac. Changes in SpotLite's own index folder are passed over. A folder that can't be watched (Linux allows only so
//! many) is looked through every ten minutes instead.

use notify::{RecursiveMode, Watcher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_secs(2);
const AT_MOST: Duration = Duration::from_secs(30);
const UNWATCHED: Duration = Duration::from_secs(600);

pub struct FolderWatcher {
    _watcher: Option<notify::RecommendedWatcher>,
    /// Folders that couldn't be watched, and why.
    pub problems: Vec<String>,
    stopped: Arc<AtomicBool>,
}

impl FolderWatcher {
    /// Watches `folders`; `changed` runs on the watcher's own thread after each burst of changes. Dropping it stops.
    pub fn start(folders: &[PathBuf], ignore: Option<PathBuf>, changed: impl Fn() + Send + 'static) -> FolderWatcher {
        let (sender, receiver) = mpsc::channel::<()>();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            // An error (events were lost, a new folder is one too many to watch) is a reason to look too.
            let Ok(event) = result else {
                let _ = sender.send(());
                return;
            };
            if event.kind.is_access() {
                return;
            }
            let ours = |path: &PathBuf| ignore.as_ref().is_some_and(|folder| path.starts_with(folder));
            if event.paths.is_empty() || !event.paths.iter().all(ours) {
                let _ = sender.send(());
            }
        });
        let mut problems = Vec::new();
        let mut watcher = match watcher {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                problems.push(error.to_string());
                None
            }
        };
        if let Some(watcher) = watcher.as_mut() {
            for folder in folders {
                if let Err(error) = watcher.watch(folder, RecursiveMode::Recursive) {
                    problems.push(format!("{}: {error}", folder.display()));
                }
            }
        }
        for problem in &problems {
            eprintln!("spotlite-app: can't watch {problem}");
        }
        let every = (!problems.is_empty()).then_some(UNWATCHED);
        let stopped = Arc::new(AtomicBool::new(false));
        {
            let stopped = stopped.clone();
            let no_watcher = watcher.is_none();   // then nobody sends: only the ten minutes are left
            std::thread::spawn(move || loop {
                if no_watcher {
                    std::thread::sleep(UNWATCHED);
                } else if !wait(&receiver, every, QUIET, AT_MOST) {
                    return;
                }
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                changed();
            });
        }
        FolderWatcher { _watcher: watcher, problems, stopped }
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

/// Waits for a burst of changes to end, or for `every` to pass without one. False once the watcher is gone.
fn wait(changes: &mpsc::Receiver<()>, every: Option<Duration>, quiet: Duration, at_most: Duration) -> bool {
    let first = match every {
        Some(every) => changes.recv_timeout(every),
        None => changes.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
    };
    match first {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => return true,
        Err(mpsc::RecvTimeoutError::Disconnected) => return false,
    }
    let started = Instant::now();
    while started.elapsed() < at_most && changes.recv_timeout(quiet).is_ok() {}
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_that_keeps_changing_is_still_looked_at() {
        let (sender, receiver) = mpsc::channel();
        let writer = std::thread::spawn(move || while sender.send(()).is_ok() { std::thread::sleep(Duration::from_millis(5)) });
        let (quiet, at_most) = (Duration::from_millis(100), Duration::from_millis(300));
        let started = Instant::now();
        assert!(wait(&receiver, None, quiet, at_most));   // it never came back while changes went on
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(receiver);
        writer.join().unwrap();
    }

    #[test]
    fn a_folder_that_cant_be_watched_is_looked_at_anyway() {
        let watcher = FolderWatcher::start(&[PathBuf::from("/no/such/folder")], None, || ());
        assert_eq!(watcher.problems.len(), 1);
        let (_sender, receiver) = mpsc::channel();
        assert!(wait(&receiver, Some(Duration::from_millis(20)), QUIET, AT_MOST));
    }
}
