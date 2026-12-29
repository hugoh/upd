//! The command run while the connection is down, repeated with exponential backoff.

use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStderr, Command as Process};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};

use crate::command::Command;
use crate::stats::status::DownActionStatus;

/// How long the stop command may run.
pub const STOP_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
const STDERR_CAP: usize = 8 * 1024;
/// How long to wait for the rest of an exited command's stderr before logging it.
const STDERR_GRACE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownAction {
    pub exec: Command,
    /// Run once when the connection comes back, if `exec` ran at least once.
    pub stop_exec: Option<Command>,
    /// Wait before the first run.
    pub after: Duration,
    /// Wait before the second run, growing by half each time after. `None` runs once.
    pub repeat: Option<Duration>,
    /// Ceiling for the growing wait.
    pub backoff_limit: Option<Duration>,
}

/// The waits between runs: `repeat`, then 1.5 times longer each time, up to `limit`.
fn schedule(repeat: Duration, limit: Option<Duration>) -> impl Iterator<Item = Duration> {
    let limit = limit.unwrap_or(Duration::MAX);
    std::iter::successors(Some(repeat.min(limit)), move |wait| {
        Some((wait.saturating_mul(3) / 2).min(limit))
    })
}

/// A running down-action loop.
#[derive(Debug)]
pub struct DownActionHandle {
    cancel: CancellationToken,
    skip_stop: Arc<AtomicBool>,
    join: JoinHandle<Option<u32>>,
    status: watch::Receiver<DownActionStatus>,
}

impl DownActionHandle {
    #[must_use]
    pub fn status(&self) -> watch::Receiver<DownActionStatus> {
        self.status.clone()
    }

    /// Ends the loop, kills the running command, then runs the stop command to completion.
    pub async fn stop(self) {
        self.end().await;
    }

    /// Like [`stop`](Self::stop), without the stop command: for when the connection has not
    /// come back, as when upd shuts down or the monitor is replaced by a reload.
    ///
    /// Returns what the stop command would have been told if the command ran, for
    /// [`DownAction::start`] to take over.
    pub async fn abandon(self) -> Option<u32> {
        self.skip_stop.store(true, Ordering::Release);
        self.end().await
    }

    async fn end(self) -> Option<u32> {
        self.cancel.cancel();
        self.join.await.unwrap_or_else(|err| {
            error!(%err, "down action task failed");
            None
        })
    }
}

impl DownAction {
    /// Starts the loop; it runs until the handle is stopped.
    ///
    /// `owed_stop` is what an [abandoned](DownActionHandle::abandon) loop returned: its command
    /// ran, so the stop command is due even if this loop never gets to run it again.
    ///
    /// The command does not run while a task on `stops`, the stop commands of earlier loops, does.
    #[must_use]
    pub fn start(&self, owed_stop: Option<u32>, stops: &TaskTracker) -> DownActionHandle {
        // Waiting for a tracker to empty needs it closed, which does not keep tasks from joining.
        stops.close();
        let cancel = CancellationToken::new();
        let skip_stop = Arc::new(AtomicBool::new(false));
        let (sender, status) = watch::channel(DownActionStatus {
            iteration: 0,
            sleep_time: self.after,
            backoff_capped: false,
        });
        debug!("starting down action loop");
        let join = tokio::spawn(self.clone().run(
            cancel.clone(),
            Arc::clone(&skip_stop),
            sender,
            owed_stop,
            stops.clone(),
        ));
        DownActionHandle {
            cancel,
            skip_stop,
            join,
            status,
        }
    }

    async fn run(
        self,
        cancel: CancellationToken,
        skip_stop: Arc<AtomicBool>,
        status: watch::Sender<DownActionStatus>,
        mut owed_stop: Option<u32>,
        stops: TaskTracker,
    ) -> Option<u32> {
        let mut waits = self
            .repeat
            .map(|repeat| schedule(repeat, self.backoff_limit));
        let mut wait = self.after;
        let mut iteration = 0_u32;
        let mut running: Option<Running> = None;

        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = async {
                    tokio::time::sleep(wait).await;
                    stops.wait().await;
                } => {}
            }

            if let Some(previous) = running.take() {
                previous.kill().await;
            }
            owed_stop = Some(iteration);
            running = Running::spawn(&self.exec, iteration);

            let Some(next) = waits.as_mut().and_then(Iterator::next) else {
                debug!("down action runs once; waiting to be stopped");
                cancel.cancelled().await;
                break;
            };
            iteration += 1;
            owed_stop = Some(iteration);
            wait = next;
            status.send_replace(DownActionStatus {
                iteration,
                sleep_time: next,
                backoff_capped: self.backoff_limit.is_some_and(|limit| next >= limit),
            });
        }

        debug!("down action loop canceled");
        if let Some(last) = running {
            last.kill().await;
        }
        if skip_stop.load(Ordering::Acquire) {
            return owed_stop;
        }
        // The stop command reports on what the command did, so it has nothing to say if it never ran.
        if let Some(iteration) = owed_stop {
            self.run_stop(iteration).await;
        }
        None
    }

    /// Runs the stop command, if there is one, to completion.
    pub async fn run_stop(self, iteration: u32) {
        if let Some(stop) = &self.stop_exec {
            run_stop_command(stop, iteration).await;
        }
    }
}

/// A started command, watched by its own task so its exit is always logged.
struct Running {
    kill: CancellationToken,
    watcher: JoinHandle<()>,
}

impl Running {
    fn spawn(command: &Command, iteration: u32) -> Option<Self> {
        info!(exec = %command, iteration, "executing command");
        let mut group = match Group::start(command, iteration) {
            Ok(group) => group,
            Err(err) => {
                error!(exec = %command, %err, "failed to run");
                return None;
            }
        };

        let kill = CancellationToken::new();
        let watcher = tokio::spawn({
            let kill = kill.clone();
            let command = command.clone();
            async move {
                tokio::select! {
                    () = kill.cancelled() => {
                        warn!(exec = %command, "killing current command");
                    }
                    () = group.wait_logged(&command) => kill.cancelled().await,
                }
                // Also when the command has exited: what it started may still be running.
                group.kill().await;
            }
        });
        Some(Self { kill, watcher })
    }

    async fn kill(self) {
        self.kill.cancel();
        let _ = self.watcher.await;
    }
}

/// A command in a process group of its own, so that killing it also reaches what it started.
///
/// The command is not reaped when it exits, only by [`kill`](Self::kill) or [`reap`](Self::reap):
/// until then its process ID, which is also the group's, cannot be given to another process, and
/// it is safe to signal the group.
struct Group {
    leader: Child,
    id: Pid,
    stderr: Stderr,
}

impl Group {
    fn start(command: &Command, iteration: u32) -> std::io::Result<Self> {
        let mut leader = Process::new(command.program())
            .args(command.args())
            .env("UPD_ITERATION", iteration.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0)
            .spawn()?;
        let id = leader
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| std::io::Error::other("the command has no process ID"))?;
        let stderr = Stderr::collect(leader.stderr.take());
        Ok(Self { leader, id, stderr })
    }

    /// Waits for the command to exit, leaving it to be reaped.
    async fn exited(&self) -> std::io::Result<ExitStatus> {
        let mut children = signal(SignalKind::child())?;
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            if let Some(status) = waitid(WaitId::Pid(self.id), options)? {
                // The encoding of `wait`: the exit code in the second byte, or the signal.
                return Ok(ExitStatus::from_raw(status.exit_status().map_or_else(
                    || status.terminating_signal().unwrap_or_default(),
                    |code| code << 8,
                )));
            }
            children.recv().await;
        }
    }

    /// Waits for the command to exit and logs a failure with what it wrote to stderr.
    async fn wait_logged(&mut self, command: &Command) {
        match self.exited().await {
            Ok(status) if status.success() => debug!(exec = %command, "command succeeded"),
            Ok(status) => {
                let stderr = self.stderr.text().await;
                warn!(exec = %command, %status, %stderr, "error executing command");
            }
            Err(err) => warn!(exec = %command, %err, "error waiting for command"),
        }
    }

    /// Kills the command and anything it started, then reaps it.
    async fn kill(mut self) {
        let _ = kill_process_group(self.id, Signal::KILL);
        self.reap().await;
    }

    /// Reaps the command, killing it if it is still running, but nothing it started.
    async fn reap(&mut self) {
        if let Err(err) = self.leader.kill().await {
            warn!(%err, "failed to kill command");
        }
    }
}

async fn run_stop_command(command: &Command, iteration: u32) {
    info!(exec = %command, iteration, "executing stop command");
    let mut group = match Group::start(command, iteration) {
        Ok(group) => group,
        Err(err) => {
            warn!(exec = %command, %err, "failed to execute stop command");
            return;
        }
    };

    if tokio::time::timeout(STOP_EXEC_TIMEOUT, group.wait_logged(command))
        .await
        .is_ok()
    {
        group.reap().await;
    } else {
        warn!(exec = %command, "stop command timed out");
        group.kill().await;
    }
}

/// The start of what a command writes to stderr, read by a task of its own until every process
/// that holds the pipe has closed it. That can be long after the command exits.
struct Stderr {
    kept: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
}

impl Stderr {
    fn collect(pipe: Option<ChildStderr>) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let reader = tokio::spawn({
            let kept = Arc::clone(&kept);
            async move {
                if let Some(pipe) = pipe {
                    read_capped(pipe, STDERR_CAP, &kept).await;
                }
            }
        });
        Self { kept, reader }
    }

    /// What an exited command wrote. Waits briefly for the reader to catch up.
    async fn text(&mut self) -> String {
        let _ = tokio::time::timeout(STDERR_GRACE, &mut self.reader).await;
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&kept).trim().to_owned()
    }
}

/// Reads to the end, keeping only the first `cap` bytes so a chatty command cannot fill the pipe.
async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize, kept: &Mutex<Vec<u8>>) {
    let mut chunk = [0_u8; 1024];
    while let Ok(read @ 1..) = reader.read(&mut chunk).await {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        let room = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&chunk[..read.min(room)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn waits_grow_by_half_up_to_the_limit() {
        let waits: Vec<_> = schedule(secs(10), Some(secs(30))).take(6).collect();

        assert_eq!(
            waits,
            [
                secs(10),
                ms(15_000),
                ms(22_500),
                secs(30),
                secs(30),
                secs(30)
            ]
        );
    }

    #[test]
    fn without_a_limit_the_waits_keep_growing_past_a_minute() {
        let waits: Vec<_> = schedule(secs(10), None).take(8).collect();

        assert!(waits.windows(2).all(|pair| pair[1] > pair[0]));
        assert!(waits[7] > secs(60));
    }

    #[test]
    fn a_limit_below_the_first_wait_applies_to_it() {
        let waits: Vec<_> = schedule(secs(10), Some(secs(5))).take(2).collect();

        assert_eq!(waits, [secs(5), secs(5)]);
    }

    #[test]
    fn the_schedule_never_ends() {
        assert_eq!(schedule(ms(1), None).take(1000).count(), 1000);
    }

    #[tokio::test]
    async fn stderr_is_capped_but_fully_drained() {
        let data = vec![b'x'; 5000];

        let kept = Mutex::default();
        let mut reader = data.as_slice();

        read_capped(&mut reader, 100, &kept).await;

        assert_eq!(kept.into_inner().unwrap().len(), 100);
        assert!(reader.is_empty());
    }

    fn append_command(file: &Path, text: &str) -> Command {
        Command::parse(&format!(
            "sh -c 'echo {text}$UPD_ITERATION >> {}'",
            file.display()
        ))
        .unwrap()
    }

    fn lines(file: &Path) -> Vec<String> {
        std::fs::read_to_string(file)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn action(dir: &Path, repeat: Option<Duration>) -> DownAction {
        DownAction {
            exec: append_command(&dir.join("exec"), "run"),
            stop_exec: Some(append_command(&dir.join("stop"), "stop")),
            after: ms(10),
            repeat,
            backoff_limit: None,
        }
    }

    #[tokio::test]
    async fn repeats_with_an_increasing_iteration_then_runs_the_stop_command() {
        let dir = tempfile::tempdir().unwrap();
        let handle = action(dir.path(), Some(ms(20))).start(None, &TaskTracker::new());

        tokio::time::sleep(ms(400)).await;
        handle.stop().await;

        let runs = lines(&dir.path().join("exec"));
        assert!(runs.len() >= 3, "expected repeated runs, got {runs:?}");
        assert_eq!(&runs[..3], ["run0", "run1", "run2"]);
        assert_eq!(lines(&dir.path().join("stop")).len(), 1);

        tokio::time::sleep(ms(100)).await;
        assert_eq!(lines(&dir.path().join("exec")).len(), runs.len());
    }

    #[tokio::test]
    async fn without_repeat_the_command_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let handle = action(dir.path(), None).start(None, &TaskTracker::new());

        tokio::time::sleep(ms(300)).await;
        handle.stop().await;

        assert_eq!(lines(&dir.path().join("exec")), ["run0"]);
        assert_eq!(lines(&dir.path().join("stop")), ["stop0"]);
    }

    #[tokio::test]
    async fn stopping_before_the_first_run_skips_the_stop_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut down = action(dir.path(), Some(ms(20)));
        down.after = secs(60);
        let handle = down.start(None, &TaskTracker::new());

        handle.stop().await;

        assert!(lines(&dir.path().join("exec")).is_empty());
        assert!(lines(&dir.path().join("stop")).is_empty());
    }

    #[tokio::test]
    async fn status_tracks_the_iteration_and_the_next_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut down = action(dir.path(), Some(ms(20)));
        down.after = secs(60);
        down.backoff_limit = Some(ms(20));
        let handle = down.start(None, &TaskTracker::new());

        assert_eq!(
            *handle.status().borrow(),
            DownActionStatus {
                iteration: 0,
                sleep_time: secs(60),
                backoff_capped: false
            }
        );
        handle.stop().await;
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_is_survived() {
        let dir = tempfile::tempdir().unwrap();
        let mut down = action(dir.path(), Some(ms(20)));
        down.exec = Command::parse("/nonexistent/upd-test-binary").unwrap();
        let handle = down.start(None, &TaskTracker::new());

        tokio::time::sleep(ms(100)).await;
        assert!(handle.status().borrow().iteration >= 1);
        handle.stop().await;

        assert_eq!(lines(&dir.path().join("stop")).len(), 1);
    }

    #[tokio::test]
    async fn the_running_command_is_killed_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let mut down = action(dir.path(), None);
        down.exec =
            Command::parse(&format!("sh -c 'sleep 1; touch {}'", marker.display())).unwrap();
        let handle = down.start(None, &TaskTracker::new());

        tokio::time::sleep(ms(200)).await;
        handle.stop().await;
        tokio::time::sleep(ms(1200)).await;

        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn abandoning_kills_the_command_but_skips_the_stop_command() {
        let dir = tempfile::tempdir().unwrap();
        let handle = action(dir.path(), Some(ms(20))).start(None, &TaskTracker::new());
        tokio::time::sleep(ms(150)).await;

        let owed_stop = handle.abandon().await;

        assert!(!lines(&dir.path().join("exec")).is_empty());
        assert!(lines(&dir.path().join("stop")).is_empty());
        assert!(owed_stop.is_some());
    }

    #[tokio::test]
    async fn a_stop_command_owed_by_an_abandoned_loop_is_run_by_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let mut down = action(dir.path(), None);
        down.after = secs(60);

        let owed_stop = down.start(Some(7), &TaskTracker::new()).abandon().await;
        assert_eq!(owed_stop, Some(7), "still owed");
        down.start(owed_stop, &TaskTracker::new()).stop().await;

        assert!(lines(&dir.path().join("exec")).is_empty());
        assert_eq!(lines(&dir.path().join("stop")), ["stop7"]);
    }

    #[tokio::test]
    async fn a_stop_command_may_leave_a_process_behind() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        let mut down = action(dir.path(), None);
        down.stop_exec = Some(
            Command::parse(&format!("sh -c '(sleep 1; touch {}) &'", done.display())).unwrap(),
        );
        let handle = down.start(Some(0), &TaskTracker::new());

        tokio::time::timeout(ms(800), handle.stop())
            .await
            .expect("it is over when the command exits");
        tokio::time::sleep(ms(1500)).await;

        assert!(done.exists(), "the background process was left alone");
    }

    #[tokio::test]
    async fn programs_started_by_the_command_are_killed_too() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut down = action(dir.path(), None);
        down.exec = Command::parse(&format!(
            "sh -c 'sleep 30 & echo $! > {}; wait'",
            pid_file.display()
        ))
        .unwrap();
        let handle = down.start(None, &TaskTracker::new());
        let pid = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            tokio::time::sleep(ms(20)).await;
        };
        assert!(process_exists(pid));

        handle.stop().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while process_exists(pid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(ms(20)).await;
        }

        assert!(!process_exists(pid), "the grandchild survived");
    }

    fn process_exists(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[tokio::test]
    async fn the_status_reports_when_the_backoff_hits_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut down = action(dir.path(), Some(ms(20)));
        down.backoff_limit = Some(ms(20));
        let handle = down.start(None, &TaskTracker::new());

        tokio::time::sleep(ms(200)).await;

        let status = *handle.status().borrow();
        assert!(status.backoff_capped);
        assert_eq!(status.sleep_time, ms(20));
        handle.stop().await;
    }

    #[tokio::test]
    async fn waiting_for_an_earlier_stop_command_can_be_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let stops = TaskTracker::new();
        stops.spawn(std::future::pending::<()>());
        let handle = action(dir.path(), None).start(None, &stops);
        tokio::time::sleep(ms(200)).await;

        tokio::time::timeout(secs(1), handle.stop())
            .await
            .expect("it does not wait for the earlier one");

        assert!(lines(&dir.path().join("exec")).is_empty());
        assert!(lines(&dir.path().join("stop")).is_empty());
    }
}
