use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MIN_UPDATE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Solving,
    Prior,
    Verifying,
    Publishing,
    Completed,
    Failed,
}

#[derive(Serialize)]
struct Snapshot {
    phase: Phase,
    attempted: usize,
    total: usize,
    solved: usize,
    skipped: usize,
    started_at: String,
}

pub struct Progress {
    path: PathBuf,
    temp: PathBuf,
    snapshot: Snapshot,
    last_update: Instant,
    enabled: bool,
}

impl Progress {
    pub fn from_env() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("ARES_PROGRESS_FILE")?);
        if path.parent() != Some(Path::new("/var/lib/ares"))
            || path.extension().is_none_or(|ext| ext != "json")
        {
            tracing::warn!("ARES_PROGRESS_FILE must name a JSON file directly in /var/lib/ares");
            return None;
        }
        Some(Self::new(path))
    }

    pub(crate) fn new(path: PathBuf) -> Self {
        let now = Utc::now();
        let temp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            now.timestamp_nanos_opt().unwrap_or_default()
        ));
        let mut reporter = Self {
            path,
            temp,
            snapshot: Snapshot {
                phase: Phase::Starting,
                attempted: 0,
                total: 0,
                solved: 0,
                skipped: 0,
                started_at: now.to_rfc3339_opts(SecondsFormat::Millis, true),
            },
            last_update: Instant::now(),
            enabled: true,
        };
        reporter.flush();
        reporter
    }

    pub fn begin(&mut self, phase: Phase, total: usize) {
        self.snapshot.phase = phase;
        self.snapshot.total = total;
        self.snapshot.attempted = 0;
        self.snapshot.solved = 0;
        self.snapshot.skipped = 0;
        self.flush();
    }

    pub fn phase(&mut self, phase: Phase) {
        if self.snapshot.phase != phase {
            self.snapshot.phase = phase;
            self.flush();
        }
    }

    pub fn record(&mut self, solved: bool) {
        self.snapshot.attempted += 1;
        if solved {
            self.snapshot.solved += 1;
        } else {
            self.snapshot.skipped += 1;
        }
        if self.snapshot.attempted == self.snapshot.total
            || self.last_update.elapsed() >= MIN_UPDATE_INTERVAL
        {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.enabled {
            return;
        }
        match self.write_snapshot() {
            Ok(()) => self.last_update = Instant::now(),
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "OPR progress file unavailable; continuing ingestion");
                self.enabled = false;
            }
        }
    }

    fn write_snapshot(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "OPR progress target is not a regular file",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let bytes = serde_json::to_vec(&self.snapshot).map_err(io::Error::other)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.temp)?;
        let result = file.write_all(&bytes);
        drop(file);
        let result = result.and_then(|()| fs::rename(&self.temp, &self.path));
        if result.is_err() {
            // Only remove the scratch file this run created, never the snapshot.
            let _ = fs::remove_file(&self.temp);
        }
        result
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    pub(crate) struct TestFile {
        directory: PathBuf,
        pub path: PathBuf,
    }

    impl TestFile {
        pub fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "ares-progress-test-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).unwrap();
            let path = directory.join("progress.json");
            Self { directory, path }
        }

        pub fn snapshot(&self) -> serde_json::Value {
            serde_json::from_slice(&fs::read(&self.path).unwrap()).unwrap()
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    #[test]
    fn snapshots_keep_actual_counts_and_reset_only_when_a_new_pass_starts() {
        let f = TestFile::new();
        let mut p = Progress::new(f.path.clone());
        let t = f.snapshot()["started_at"].clone();
        assert_eq!(f.snapshot()["phase"], "starting");
        p.begin(Phase::Solving, 2);
        p.last_update = Instant::now() - MIN_UPDATE_INTERVAL;
        p.record(false);
        let value = f.snapshot();
        assert_eq!(value["phase"], "solving");
        assert_eq!(value["attempted"], 1);
        assert_eq!(value["total"], 2);
        assert_eq!(value["solved"], 0);
        assert_eq!(value["skipped"], 1);
        p.record(true);
        assert_eq!(f.snapshot()["solved"], 1);
        p.phase(Phase::Verifying);
        assert_eq!(f.snapshot()["attempted"], 2);
        p.begin(Phase::Prior, 1);
        assert_eq!(f.snapshot()["attempted"], 0);
        p.record(true);
        p.phase(Phase::Publishing);
        p.phase(Phase::Completed);
        let value = f.snapshot();
        assert_eq!(value["phase"], "completed");
        assert_eq!(value["attempted"], value["total"]);
        assert_eq!(value["solved"], 1);
        assert_eq!(value["skipped"], 0);
        assert_eq!(value["started_at"], t);
        assert_eq!(value.as_object().unwrap().len(), 6);
        assert_eq!(fs::read_dir(f.directory.clone()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&f.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn nonregular_targets_disable_telemetry_without_touching_their_contents() {
        let f = TestFile::new();
        let protected = f.directory.join("protected");
        fs::write(&protected, "untouched").unwrap();
        std::os::unix::fs::symlink(&protected, &f.path).unwrap();
        let mut p = Progress::new(f.path.clone());
        assert!(!p.enabled);
        p.begin(Phase::Solving, 1);
        p.record(true);
        assert_eq!(fs::read_to_string(protected).unwrap(), "untouched");
        assert!(
            fs::symlink_metadata(&f.path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}
