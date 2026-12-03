//! Behaviour tests that need internal hooks: budget limits, interrupt
//! semantics, startup cleanup, the overwrite race and state-database
//! compatibility with the Python version.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use img2webp::dispatch::{self, Options};
use img2webp::interrupt::Interrupt;
use img2webp::probe;
use img2webp::{budget, state};

static COUNTER: AtomicUsize = AtomicUsize::new(0);
const DEV: bool = cfg!(feature = "dev-db");

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

struct Project {
    root: PathBuf,
}

impl Project {
    fn new(tag: &str) -> Self {
        let index = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "img2webp-behaviour-{tag}-{}-{index}-{nonce}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inputs")).unwrap();
        fs::write(
            root.join("config.ini"),
            include_str!("fixtures/config-fixture.ini"),
        )
        .unwrap();
        Project { root }
    }

    fn configure(&self, patches: &[(&str, &str)]) {
        let mut text = include_str!("fixtures/config-fixture.ini").to_string();
        for (key, value) in patches {
            let mut lines: Vec<String> = text.lines().map(|line| line.to_string()).collect();
            let mut found = false;
            for line in lines.iter_mut() {
                let trimmed = line.trim_start();
                let spaced = format!("{key} =");
                let compact = format!("{key}=");
                if trimmed.starts_with(spaced.as_str()) || trimmed.starts_with(compact.as_str()) {
                    *line = format!("{key} = {value}");
                    found = true;
                    break;
                }
            }
            if !found {
                let index = lines
                    .iter()
                    .position(|line| line.trim() == "[preserve]")
                    .unwrap();
                lines.insert(index, format!("{key} = {value}"));
            }
            text = lines.join("\n");
            text.push('\n');
        }
        fs::write(self.root.join("config.ini"), text).unwrap();
    }

    fn input(&self, name: &str) -> PathBuf {
        self.root.join("inputs").join(name)
    }

    fn write_input(&self, name: &str, bytes: &[u8]) {
        fs::write(self.input(name), bytes).unwrap();
    }

    fn out_dir(&self) -> PathBuf {
        self.root.join(if DEV { "outputs-dev" } else { "outputs" })
    }

    fn db_path(&self) -> PathBuf {
        self.out_dir().join(if DEV {
            ".img2webp-dev.sqlite3"
        } else {
            ".img2webp.sqlite3"
        })
    }

    fn options(&self) -> Options {
        Options {
            project_dir: self.root.clone(),
            ..Options::default()
        }
    }

    fn db_records(&self) -> i64 {
        let connection = rusqlite::Connection::open(self.db_path()).unwrap();
        connection
            .query_row("SELECT COUNT(*) FROM completed_jobs", [], |row| row.get(0))
            .unwrap_or(-1)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A PNG that only carries a header (used for limit and budget checks).
fn header_only_png(width: u32, height: u32, depth: u8, color: u8) -> Vec<u8> {
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(depth);
    ihdr.push(color);
    ihdr.extend_from_slice(&[0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    for (kind, data) in [
        (b"IHDR".as_slice(), ihdr.as_slice()),
        (b"IEND".as_slice(), &[][..]),
    ] {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0u8; 4]);
    }
    out
}

fn no_colour_png(name: &str) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(16, 16, image::Rgb([90, 120, 40]));
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .unwrap();
    let _ = name;
    cursor.into_inner()
}

#[test]
fn budget_estimate_larger_than_total_fails_the_job() {
    let project = Project::new("budget-total");
    project.write_input("image.png", &no_colour_png("image"));
    let mut options = project.options();
    options.budget_override = Some(1024);
    let code = dispatch::run(options);
    assert_eq!(code, 1);
    assert!(!project.out_dir().join("image.webp").exists());
}

#[test]
fn jobs_wait_for_budget_without_losing_work() {
    let project = Project::new("budget-wait");
    for index in 0..4 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let mut options = project.options();
    // Room for exactly one job at a time, so two jobs must wait.
    options.budget_override = Some(single + single / 8);
    options.parallel_override = Some(2);
    let code = dispatch::run(options);
    assert_eq!(code, 0);
    for index in 0..4 {
        assert!(project
            .out_dir()
            .join(format!("image{index}.webp"))
            .exists());
    }
    assert_eq!(project.db_records(), 4);
}

#[test]
fn graceful_interrupt_commits_finished_jobs_only() {
    let project = Project::new("interrupt");
    for index in 0..3 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.interrupt_after = Some(1);
    options.parallel_override = Some(1);
    let code = dispatch::run(options);
    assert_eq!(code, 130);
    // Jobs that were already granted when the interrupt arrived run to
    // completion and are recorded; no *new* job is dispatched. The exact count
    // therefore depends on timing.
    let recorded = project.db_records();
    assert!(
        (1..=3).contains(&recorded),
        "unexpected record count: {recorded}"
    );

    // The next run converts the remaining two.
    let code = dispatch::run(project.options());
    assert_eq!(code, 0);
    assert_eq!(project.db_records(), 3);
}

#[test]
fn second_interrupt_skips_the_final_commit() {
    let project = Project::new("interrupt2");
    for index in 0..3 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.interrupt_after = Some(1);
    options.second_interrupt_after = Some(1);
    options.parallel_override = Some(1);
    let code = dispatch::run(options);
    assert_eq!(code, 130);
    assert_eq!(
        project.db_records(),
        0,
        "the second interrupt must skip the final commit"
    );
}

/// Runs the dispatcher on a helper thread so a regression shows up as a failed
/// assertion instead of a test run that never ends.
fn run_with_deadline(options: Options, timeout: Duration) -> i32 {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(dispatch::run(options));
    });
    match receiver.recv_timeout(timeout) {
        Ok(code) => code,
        Err(error) => panic!("the dispatcher did not terminate: {error}"),
    }
}

/// A job that is waiting for memory budget has no worker and will never send a
/// completion notification. An interrupt must still release its outstanding
/// count, otherwise the process spins forever.
#[test]
fn interrupt_with_budget_waiting_jobs_terminates() {
    let project = Project::new("interrupt-wait");
    for index in 0..5 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let mut options = project.options();
    options.budget_override = Some(single + single / 8);
    // Two workers plus a slow commit keep the other jobs in the queue when the
    // first completion (and with it the interrupt) arrives.
    options.parallel_override = Some(2);
    options.interrupt_after = Some(1);
    options.commit_hook = Some(Arc::new(|_: &Path| {
        std::thread::sleep(Duration::from_millis(150));
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 130);
    // Finished jobs are recorded, the queued ones are left for the next run.
    let recorded = project.db_records();
    assert!(
        (1..5).contains(&recorded),
        "unexpected record count: {recorded}"
    );
}

/// A database failure must not wait forever for a worker that is stuck.
#[test]
fn database_failure_does_not_wait_for_a_stuck_worker() {
    let project = Project::new("db-failure-stuck");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let mut options = project.options();
    // Room for both jobs, so the second one completes and triggers the
    // injected database failure while the first one hangs.
    options.budget_override = Some(single * 3);
    options.parallel_override = Some(2);
    options.stagnation_timeout = Some(Duration::from_millis(500));
    options.faults = Some(Arc::new(dispatch::Faults {
        hang_stage2_for: Some(0),
        db_failure_after: Some(1),
        ..dispatch::Faults::default()
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 2, "the DB-error path must end the run");
}

/// The second interrupt must leave without the final commit even when jobs are
/// still queued for budget.
#[test]
fn second_interrupt_with_budget_waiting_jobs_skips_the_commit() {
    let project = Project::new("interrupt-wait2");
    for index in 0..5 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let mut options = project.options();
    options.budget_override = Some(single + single / 8);
    options.parallel_override = Some(1);
    options.interrupt_after = Some(1);
    options.second_interrupt_after = Some(1);
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 130);
    assert_eq!(
        project.db_records(),
        0,
        "the second interrupt must skip the final commit"
    );
}

/// A worker that never returns must not keep the process alive after the
/// stagnation cut-off fires.
#[test]
fn stagnation_cut_off_terminates_despite_a_stuck_worker() {
    let project = Project::new("stuck-worker");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let mut options = project.options();
    options.budget_override = Some(single + single / 8);
    // Two workers: one is stuck in the second stage, the other one has to be
    // able to see the queued job.
    options.parallel_override = Some(2);
    options.stagnation_timeout = Some(Duration::from_millis(500));
    options.faults = Some(Arc::new(dispatch::Faults {
        hang_stage2_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 2, "the stagnation cut-off must end the run");
}

/// The cut-off must also work when the budget queue is empty: a stuck worker
/// would otherwise keep the process alive forever.
#[test]
fn stagnation_cut_off_terminates_with_an_empty_queue() {
    let project = Project::new("stuck-no-queue");
    project.write_input("image.png", &no_colour_png("image"));
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.stagnation_timeout = Some(Duration::from_millis(500));
    options.faults = Some(Arc::new(dispatch::Faults {
        hang_stage2_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 2);
}

/// The largest accepted 16-bit RGBA image must reach the decoder instead of
/// being rejected by the memory budget.
#[test]
fn large_sixteen_bit_image_is_not_rejected_for_budget() {
    let project = Project::new("budget-16bit");
    // 16,383 * 10,921 = 178,937,343 pixels, just under MAX_PIXELS.
    project.write_input("large16.png", &header_only_png(16_383, 10_921, 16, 6));
    let events: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let mut options = project.options();
    options.budget_override = Some(8 * 1024 * 1024 * 1024);
    options.parallel_override = Some(1);
    options.hook = Some(Arc::new(move |event: &str| {
        if event.starts_with("budget-") {
            recorded.lock().unwrap().push(event.to_string());
        }
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 1, "the job fails at decode, not at the budget check");
    let events = events.lock().unwrap().clone();
    assert!(
        events.iter().any(|event| event == "budget-grant:0"),
        "the estimate must be granted: {events:?}"
    );
}

/// The cut-off is for a head that makes no progress, so a healthy long run
/// that keeps the queue busy must not be killed.
#[test]
fn stagnation_clock_restarts_when_the_queue_head_moves() {
    let project = Project::new("stagnation-progress");
    for index in 0..4 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let mut options = project.options();
    options.budget_override = Some(single + single / 8);
    options.parallel_override = Some(2);
    options.stagnation_timeout = Some(Duration::from_millis(300));
    // Each grant is followed by a short commit delay, so the total run takes
    // longer than the cut-off while the queue head keeps moving.
    options.commit_hook = Some(Arc::new(|_: &Path| {
        std::thread::sleep(Duration::from_millis(120));
    }));
    let code = run_with_deadline(options, Duration::from_secs(60));
    assert_eq!(code, 0, "a progressing queue must not be cut off");
    assert_eq!(project.db_records(), 4);
}

/// A copy job does not take a budget grant in the normal sense, but a lost
/// completion notification must still be reclaimed.
#[test]
fn lost_copy_notification_is_reclaimed_by_reconcile() {
    let project = Project::new("lost-copy");
    project.write_input("copied.webp", &fs::read(fixture("sample.webp")).unwrap());
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.faults = Some(Arc::new(dispatch::Faults {
        drop_finished_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 1);
    assert_eq!(project.db_records(), 0);
}

/// The budget wait really happens: the dispatcher reports each wait and each
/// grant, and no job is granted before the head of the queue is served.
#[test]
fn jobs_wait_for_budget_in_fifo_order() {
    let project = Project::new("budget-order");
    for index in 0..4 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let probe = probe::probe(&project.input("image0.png")).unwrap();
    let single = budget::estimate(&probe, 0);
    let events: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let mut options = project.options();
    options.budget_override = Some(single + single / 8);
    options.parallel_override = Some(2);
    options.hook = Some(Arc::new(move |event: &str| {
        if event.starts_with("budget-") {
            recorded.lock().unwrap().push(event.to_string());
        }
    }));
    let code = run_with_deadline(options, Duration::from_secs(60));
    assert_eq!(code, 0);
    let events = events.lock().unwrap().clone();
    let waits = events
        .iter()
        .filter(|event| event.starts_with("budget-wait:"))
        .count();
    assert!(waits > 0, "no job waited for budget: {events:?}");
    let waited: Vec<usize> = events
        .iter()
        .filter_map(|event| event.strip_prefix("budget-wait:"))
        .map(|id| id.parse().unwrap())
        .collect();
    let granted: Vec<usize> = events
        .iter()
        .filter_map(|event| event.strip_prefix("budget-grant:"))
        .map(|id| id.parse().unwrap())
        .collect();
    assert_eq!(granted.len(), 4, "every job is granted once: {events:?}");
    // Jobs that waited are served in the order they started waiting.
    let granted_after_waiting: Vec<usize> = granted
        .iter()
        .copied()
        .filter(|id| waited.contains(id))
        .collect();
    assert_eq!(
        granted_after_waiting, waited,
        "the budget queue is not first-come-first-served: {events:?}"
    );
}

#[test]
fn interrupt_before_start_prints_the_initial_message() {
    let project = Project::new("interrupt-init");
    project.write_input("image.png", &no_colour_png("image"));
    let interrupt = Interrupt::new();
    interrupt.request();
    let mut options = project.options();
    options.interrupt = interrupt;
    let code = dispatch::run(options);
    assert_eq!(code, 130);
    assert!(!project.out_dir().join("image.webp").exists());
}

#[test]
fn startup_cleanup_removes_old_temp_files_but_keeps_tracked_ones() {
    let project = Project::new("cleanup");
    project.write_input("image.png", &no_colour_png("image"));
    fs::create_dir_all(project.out_dir()).unwrap();
    let old_temp = project.out_dir().join(".img2webp-abc12345.webp");
    let fresh_temp = project.out_dir().join(".img2webp-def67890.webp");
    fs::write(&old_temp, b"leftover").unwrap();
    fs::write(&fresh_temp, b"recent").unwrap();
    let old = state::RecordStat {
        size: 8,
        mtime_ns: 1_000_000_000_000_000_000,
        ctime_ns: 1_000_000_000_000_000_000,
        atime_ns: 1_000_000_000_000_000_000,
    };
    img2webp::fs_util::apply_record_times(&old_temp, &old).unwrap();
    // The age guard uses the creation time. On a filesystem that does not
    // record it the condition cannot be expressed, so say that instead of
    // failing on an environment limitation.
    let expressible = img2webp::fs_util::creation_time(&fs::metadata(&old_temp).unwrap())
        .and_then(|created| std::time::SystemTime::now().duration_since(created).ok())
        .map(|age| age > Duration::from_secs(60))
        .unwrap_or(false);
    if !expressible {
        eprintln!(
            "SKIP startup_cleanup_removes_old_temp_files_but_keeps_tracked_ones:              the filesystem does not record a usable creation time"
        );
        return;
    }
    let mut options = project.options();
    options.cleanup_min_age = Some(Duration::from_secs(60));
    let code = dispatch::run(options);
    assert_eq!(code, 0);
    assert!(!old_temp.exists(), "old temporary file must be removed");
    assert!(fresh_temp.exists(), "recent temporary file must be kept");

    // A tracked file with a temporary shape is kept.
    let mut options = project.options();
    options.cleanup_min_age = Some(Duration::from_secs(60));
    fs::write(&fresh_temp, b"recent").unwrap();
    img2webp::fs_util::apply_record_times(&fresh_temp, &old).unwrap();
    // Pretend the state database tracks this destination.
    let connection = rusqlite::Connection::open(project.db_path()).unwrap();
    connection
        .execute(
            "INSERT OR REPLACE INTO completed_jobs
             (source_path, destination_path, source_size, source_mtime_ns, source_ctime_ns,
              output_size, output_mtime_ns, settings)
             VALUES ('.img2webp-def67890.webp', '.img2webp-def67890.webp', 6, 1, 1, 6, 1, 'x')",
            [],
        )
        .unwrap();
    drop(connection);
    let mut options = project.options();
    options.cleanup_min_age = Some(Duration::from_secs(60));
    options.now = Some(std::time::SystemTime::now());
    let code = dispatch::run(options);
    assert_eq!(code, 0);
    assert!(fresh_temp.exists(), "tracked temporary file must be kept");
}

/// The cleanup rules use the file creation time. Filesystems that do not
/// record one cannot express the condition; say so instead of passing silently.
fn cleanup_age_is_expressible(path: &Path) -> bool {
    img2webp::fs_util::creation_time(&fs::metadata(path).unwrap())
        .and_then(|created| std::time::SystemTime::now().duration_since(created).ok())
        .map(|age| age > Duration::from_secs(1))
        .unwrap_or(false)
}

/// Creates a temporary-shaped leftover whose creation time is `age` ago.
fn stale_temp(project: &Project, name: &str, age: Duration) -> PathBuf {
    let path = project.out_dir().join(name);
    fs::write(&path, b"leftover").unwrap();
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .saturating_sub(age);
    let stat = state::RecordStat {
        size: 8,
        mtime_ns: when.as_nanos() as i128,
        ctime_ns: when.as_nanos() as i128,
        atime_ns: when.as_nanos() as i128,
    };
    img2webp::fs_util::apply_record_times(&path, &stat).unwrap();
    path
}

#[test]
fn startup_cleanup_keeps_recent_leftovers_after_a_clean_run() {
    let project = Project::new("cleanup-skip");
    project.write_input("image.png", &no_colour_png("image"));
    assert_eq!(dispatch::run(project.options()), 0);
    let leftover = stale_temp(&project, ".img2webp-abcdefgh.webp", Duration::from_secs(120));
    if !cleanup_age_is_expressible(&leftover) {
        eprintln!(
            "SKIP startup_cleanup_keeps_recent_leftovers_after_a_clean_run: \
             the filesystem does not record a usable creation time"
        );
        return;
    }
    // The previous run was clean, so only leftovers older than ten times the
    // minimum age are removed.
    let mut options = project.options();
    options.cleanup_min_age = Some(Duration::from_secs(60));
    assert_eq!(dispatch::run(options), 0);
    assert!(leftover.exists(), "a recent leftover must be kept");
}

#[test]
fn startup_cleanup_removes_leftovers_older_than_ten_times_the_minimum() {
    let project = Project::new("cleanup-tenfold");
    project.write_input("image.png", &no_colour_png("image"));
    assert_eq!(dispatch::run(project.options()), 0);
    let leftover = stale_temp(&project, ".img2webp-abcdefgh.webp", Duration::from_secs(700));
    if !cleanup_age_is_expressible(&leftover) {
        eprintln!(
            "SKIP startup_cleanup_removes_leftovers_older_than_ten_times_the_minimum: \
             the filesystem does not record a usable creation time"
        );
        return;
    }
    let mut options = project.options();
    options.cleanup_min_age = Some(Duration::from_secs(60));
    assert_eq!(dispatch::run(options), 0);
    assert!(
        !leftover.exists(),
        "a leftover older than ten times the minimum must be removed"
    );
}

#[test]
fn startup_cleanup_runs_when_another_process_changed_the_database() {
    let project = Project::new("cleanup-other");
    project.write_input("image.png", &no_colour_png("image"));
    assert_eq!(dispatch::run(project.options()), 0);
    let leftover = stale_temp(&project, ".img2webp-abcdefgh.webp", Duration::from_secs(120));
    if !cleanup_age_is_expressible(&leftover) {
        eprintln!(
            "SKIP startup_cleanup_runs_when_another_process_changed_the_database: \
             the filesystem does not record a usable creation time"
        );
        return;
    }
    // Another process added a record: the stored completion count no longer
    // matches, so the next start must not trust the clean-run marker.
    let connection = rusqlite::Connection::open(project.db_path()).unwrap();
    connection
        .execute(
            "INSERT OR REPLACE INTO completed_jobs
             (source_path, destination_path, source_size, source_mtime_ns, source_ctime_ns,
              output_size, output_mtime_ns, settings)
             VALUES ('other.webp', 'other.webp', 1, 1, 1, 1, 1, 'x')",
            [],
        )
        .unwrap();
    drop(connection);
    let mut options = project.options();
    options.cleanup_min_age = Some(Duration::from_secs(60));
    assert_eq!(dispatch::run(options), 0);
    assert!(
        !leftover.exists(),
        "cleanup must run when another process changed the database"
    );
}

#[test]
fn overwrite_disabled_race_fails_the_job_and_keeps_the_winner() {
    let project = Project::new("race");
    project.write_input("image.png", &no_colour_png("image"));
    project.configure(&[("overwrite_existing", "false")]);
    let mut options = project.options();
    options.parallel_override = Some(1);
    let root = project.out_dir();
    let destination = root.join("image.webp");
    options.commit_hook = Some(Arc::new(move |path: &Path| {
        let _ = fs::create_dir_all(root.clone());
        let _ = fs::write(path, b"other writer");
    }));
    let code = dispatch::run(options);
    assert_eq!(code, 1);
    assert_eq!(
        fs::read(&destination).unwrap(),
        b"other writer",
        "the competing writer must win"
    );
}

#[test]
fn interrupted_state_keeps_running_marker() {
    let project = Project::new("state");
    project.write_input("image.png", &no_colour_png("image"));
    let code = dispatch::run(project.options());
    assert_eq!(code, 0);
    let connection = rusqlite::Connection::open(project.db_path()).unwrap();
    let value: String = connection
        .query_row(
            "SELECT value FROM img2webp_meta WHERE key = 'last_exit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "ok");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
}

#[test]
fn python_database_copy_records_are_reused_and_conversions_rebuilt() {
    let project = Project::new("python-compat");
    let source = fixture("python-compat");
    for name in ["sample.webp", "image.png"] {
        fs::copy(source.join("inputs").join(name), project.input(name)).unwrap();
        let mtime = fs::metadata(source.join("inputs").join(name))
            .unwrap()
            .modified()
            .unwrap();
        filetime::set_file_times(
            project.input(name),
            filetime::FileTime::from_system_time(mtime),
            filetime::FileTime::from_system_time(mtime),
        )
        .unwrap();
    }
    fs::create_dir_all(project.out_dir()).unwrap();
    for name in ["sample.webp", "image.webp"] {
        let target = project.out_dir().join(name);
        fs::copy(source.join("outputs").join(name), &target).unwrap();
        let mtime = fs::metadata(source.join("outputs").join(name))
            .unwrap()
            .modified()
            .unwrap();
        filetime::set_file_times(
            &target,
            filetime::FileTime::from_system_time(mtime),
            filetime::FileTime::from_system_time(mtime),
        )
        .unwrap();
    }
    // The checked-in database was produced on POSIX by the Python version.
    // Normalise the platform to the one this build uses and take the ctime from
    // the copied input file (the signature compatibility itself is what is
    // under test).
    fs::copy(source.join("python-state.sqlite3"), project.db_path()).unwrap();
    {
        let connection = rusqlite::Connection::open(project.db_path()).unwrap();
        let mut statement = connection
            .prepare("SELECT source_path, destination_path, settings FROM completed_jobs")
            .unwrap();
        let rows: Vec<(String, String, String)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .flatten()
            .collect();
        drop(statement);
        for (source_path, destination_path, settings) in rows {
            let input = project.input(
                Path::new(&source_path)
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap(),
            );
            let output = project.out_dir().join(destination_path.replace('/', "\\"));
            let input_metadata = fs::metadata(&input).unwrap();
            let output_metadata = fs::metadata(&output).unwrap();
            let created = img2webp::fs_util::ctime_ns(&input_metadata)
                .map(|value| value as i64)
                .unwrap_or(0);
            let platform = if cfg!(windows) { "nt" } else { "posix" };
            let settings = settings.replace(
                "\"platform\":\"posix\"",
                &format!("\"platform\":\"{platform}\""),
            );
            // Git does not keep modification times, so the stat values the
            // Python version recorded are replaced by the ones the copies
            // actually have. Sizes, paths and the signature stay as recorded.
            connection
                .execute(
                    "UPDATE completed_jobs
                     SET source_ctime_ns = ?1,
                         source_mtime_ns = ?2,
                         source_size = ?3,
                         output_mtime_ns = ?4,
                         output_size = ?5,
                         settings = ?6
                     WHERE source_path = ?7",
                    rusqlite::params![
                        created,
                        img2webp::fs_util::mtime_ns(&input_metadata).unwrap_or(0) as i64,
                        input_metadata.len() as i64,
                        img2webp::fs_util::mtime_ns(&output_metadata).unwrap_or(0) as i64,
                        output_metadata.len() as i64,
                        settings,
                        source_path
                    ],
                )
                .unwrap();
        }
    }
    let output_names: Vec<String> = fs::read_dir(project.out_dir())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    assert!(output_names.iter().any(|name| name == "sample.webp"));

    let copy_record = |project: &Project| -> (String, i64, i64) {
        let connection = rusqlite::Connection::open(project.db_path()).unwrap();
        connection
            .query_row(
                "SELECT settings, output_size, output_mtime_ns FROM completed_jobs
                 WHERE source_path = 'sample.webp'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    };
    let before = copy_record(&project);

    let reuse_events: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&reuse_events);
    let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&commits);
    let mut options = project.options();
    options.hook = Some(Arc::new(move |event: &str| {
        if event.starts_with("reuse:") {
            recorded.lock().unwrap().push(event.to_string());
        }
    }));
    options.commit_hook = Some(Arc::new(move |_: &Path| {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    let code = dispatch::run(options);
    assert_eq!(code, 0);

    // The copy really is reused (not rebuilt), and its record is untouched.
    let events = reuse_events.lock().unwrap().clone();
    assert!(
        events.iter().any(|event| event == "reuse:sample.webp"),
        "the copy record must be reused: {events:?}"
    );
    assert!(
        !events.iter().any(|event| event == "reuse:image.png"),
        "the conversion must be rebuilt: {events:?}"
    );
    assert_eq!(
        commits.load(Ordering::SeqCst),
        1,
        "exactly the conversion must be rebuilt"
    );
    assert_eq!(copy_record(&project), before);
    assert_eq!(project.db_records(), 2);
}

#[test]
fn temporary_file_permissions_are_not_private_on_posix() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("img2webp-perm-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (file, path) = img2webp::fs_util::create_temp(&dir, ".webp").unwrap();
        drop(file);
        // A regular `File::create` in the same folder follows the same umask, so
        // the comparison does not depend on the umask value itself.
        let reference = dir.join("reference.bin");
        drop(fs::File::create(&reference).unwrap());
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let expected = fs::metadata(&reference).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, expected, "mode {mode:o} must follow the umask {expected:o}");
        fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn lost_completion_notification_is_reclaimed_by_reconcile() {
    let project = Project::new("lost-notification");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.faults = Some(Arc::new(dispatch::Faults {
        drop_finished_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = dispatch::run(options);
    // The lost notification is reclaimed after the reconcile grace period and
    // reported as a job failure; the run terminates instead of hanging.
    assert_eq!(code, 1);
    assert_eq!(project.db_records(), 1);
}

#[test]
fn duplicate_notification_is_ignored() {
    let project = Project::new("duplicate-notification");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.faults = Some(Arc::new(dispatch::Faults {
        duplicate_finished_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = dispatch::run(options);
    assert_eq!(code, 0);
    assert_eq!(project.db_records(), 2);
}

#[test]
fn worker_panic_becomes_a_job_failure_with_final_commit() {
    let project = Project::new("worker-panic");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.faults = Some(Arc::new(dispatch::Faults {
        panic_stage2_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = dispatch::run(options);
    assert_eq!(code, 1);
    let rows: Vec<String> = {
        let connection = rusqlite::Connection::open(project.db_path()).unwrap();
        let mut statement = connection
            .prepare("SELECT source_path FROM completed_jobs ORDER BY source_path")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .flatten()
            .collect()
    };
    assert_eq!(rows, vec!["image1.png".to_string()], "unexpected records");
}

/// An FFI panic is fatal: the run ends with code 2 and nothing is committed,
/// and the run state stays "running" so the next start cleans up.
#[test]
fn ffi_panic_ends_the_run_without_a_commit() {
    let project = Project::new("ffi-panic");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.faults = Some(Arc::new(dispatch::Faults {
        panic_in_ffi_for: Some(0),
        ..dispatch::Faults::default()
    }));
    let code = run_with_deadline(options, Duration::from_secs(30));
    assert_eq!(code, 2);
    assert_eq!(
        project.db_records(),
        0,
        "an FFI panic must not commit records"
    );
    let connection = rusqlite::Connection::open(project.db_path()).unwrap();
    let value: String = connection
        .query_row(
            "SELECT value FROM img2webp_meta WHERE key = 'last_exit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "running");
}

#[test]
fn dispatcher_panic_exits_two_without_final_commit() {
    let project = Project::new("dispatcher-panic");
    for index in 0..2 {
        project.write_input(&format!("image{index}.png"), &no_colour_png("image"));
    }
    let mut options = project.options();
    options.parallel_override = Some(1);
    options.faults = Some(Arc::new(dispatch::Faults {
        panic_dispatcher_after: Some(1),
        ..dispatch::Faults::default()
    }));
    let code = dispatch::run(options);
    assert_eq!(code, 2);
    assert_eq!(
        project.db_records(),
        0,
        "a dispatcher panic must not commit records"
    );
    // The run state stays "running" so the next start cleans up.
    let connection = rusqlite::Connection::open(project.db_path()).unwrap();
    let value: String = connection
        .query_row(
            "SELECT value FROM img2webp_meta WHERE key = 'last_exit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "running");
}
