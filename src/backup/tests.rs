use super::*;
use crate::{
    clock::Stamp,
    db::Store,
    model::{Action, Aggregator, KEYBOARD},
};

fn source(root: &Path) -> (PathBuf, Store) {
    let path = root.join("live.db");
    let mut store = Store::open(&path, "test-boot", r#"{"keyboard_name":"fixture"}"#).unwrap();
    let stamp = |mono_us| Stamp {
        mono_us,
        utc_us: 1_000_000 + mono_us,
        boot_us: mono_us,
    };
    let mut agg = Aggregator::new(stamp(0));
    agg.coverage(stamp(0), KEYBOARD, true, false);
    agg.input(stamp(100), 100, Action::Key);
    store.write(&agg.finish(stamp(3_000_000), false)).unwrap();
    (path, store)
}
fn make(path: &Path, dest: &Path) -> Status {
    create(
        path,
        dest,
        None,
        Duration::from_secs(5),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap()
}

#[test]
fn live_wal_snapshot_restores_without_original_and_supports_new_writes() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    assert!(path.with_file_name("live.db-wal").metadata().unwrap().len() > 0);
    let dest = root.path().join("published");
    let report = make(&path, &dest);
    let snapshot = &report.state.last_success.as_ref().unwrap().snapshot;
    assert_eq!(fs::read_dir(snapshot).unwrap().count(), 2);
    let manifest = verify(snapshot).unwrap();
    assert_eq!(manifest.sqlite_version, rusqlite::version());
    assert_eq!(manifest.coverage.intervals, 2);
    assert_eq!(fs::metadata(snapshot).unwrap().mode() & 0o777, 0o700);
    let restored = root.path().join("restored");
    fs::create_dir(&restored).unwrap();
    for name in [DATABASE, MANIFEST] {
        fs::copy(snapshot.join(name), restored.join(name)).unwrap();
    }
    drop(store);
    fs::remove_file(path).unwrap();
    verify(&restored).unwrap();
    let read = crate::db::status(&restored.join(DATABASE)).unwrap();
    assert_eq!(read.run_id, Some(1));
    let mut store = Store::open(&restored.join(DATABASE), "restored-boot", "{}").unwrap();
    let stamp = |mono_us| Stamp {
        mono_us,
        utc_us: 10_000_000 + mono_us,
        boot_us: mono_us,
    };
    let mut agg = Aggregator::new(stamp(0));
    agg.coverage(stamp(0), KEYBOARD, true, false);
    agg.input(stamp(100), 100, Action::Key);
    agg.input(stamp(200), 200, Action::Key);
    agg.event(crate::model::Event::new(
        "restore_probe",
        stamp(300),
        "{}".into(),
    ));
    store.write(&agg.finish(stamp(3_000_000), false)).unwrap();
    drop(store);
    let reopened =
        Connection::open_with_flags(restored.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(
        reopened
            .query_row(
                "SELECT sum(key_downs) FROM intervals WHERE run_id=2",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        2
    );
    assert_eq!(reopened.query_row("SELECT count(*) FROM events WHERE run_id=2 AND kind='restore_probe' AND details='{}'", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
    assert_eq!(
        reopened
            .query_row("select sum(key_downs) from intervals", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        3
    );
    assert_eq!(
        crate::db::status(&restored.join(DATABASE)).unwrap().run_id,
        Some(2)
    );
    verify(snapshot).unwrap(); // Restoring never changes the published artifact.
}

#[test]
fn failed_attempt_preserves_success_and_cleans_owned_staging() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let dest = root.path().join("published");
    let previous = make(&path, &dest).state.last_success.unwrap().snapshot;
    assert!(
        create(
            &path,
            &dest,
            None,
            Duration::ZERO,
            Arc::new(AtomicBool::new(false))
        )
        .is_err()
    );
    let report = status(&dest).unwrap();
    assert!(report.state.last_error.unwrap().contains("deadline"));
    assert!(report.state.attempt_finished_utc_us.is_some());
    assert_eq!(report.state.last_success.unwrap().snapshot, previous);
    assert_eq!(report.snapshot_directories, 1);
    verify(&previous).unwrap();
    assert!(
        fs::read_dir(control_path(&dest).unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("staging-"))
    );
}

#[test]
fn checksum_corruption_missing_file_and_sidecars_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let snapshot = make(&path, &root.path().join("published"))
        .state
        .last_success
        .unwrap()
        .snapshot;
    let copy = root.path().join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(snapshot.join(MANIFEST), copy.join(MANIFEST)).unwrap();
    assert!(verify(&copy).is_err());
    fs::copy(snapshot.join(DATABASE), copy.join(DATABASE)).unwrap();
    fs::write(copy.join("activity.db-wal"), []).unwrap();
    assert!(verify(&copy).unwrap_err().to_string().contains("sidecar"));
    fs::remove_file(copy.join("activity.db-wal")).unwrap();
    OpenOptions::new()
        .append(true)
        .open(copy.join(DATABASE))
        .unwrap()
        .write_all(b"corruption")
        .unwrap();
    assert!(verify(&copy).unwrap_err().to_string().contains("checksum"));
    verify(&snapshot).unwrap();
}

#[test]
fn refuses_overlap_foreign_database_and_destination_reuse() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let stop = || Arc::new(AtomicBool::new(false));
    assert!(create(&path, root.path(), None, Duration::from_secs(5), stop()).is_err());
    let dest = root.path().join("published");
    make(&path, &dest);
    let other = root.path().join("other.db");
    Connection::open(&other)
        .unwrap()
        .execute_batch("create table foreign_data(x);")
        .unwrap();
    assert!(
        create(&other, &dest, None, Duration::from_secs(5), stop())
            .unwrap_err()
            .to_string()
            .contains("different database")
    );
    let foreign_dest = root.path().join("foreign");
    assert!(create(&other, &foreign_dest, None, Duration::from_secs(5), stop()).is_err());
    assert_eq!(fs::read_dir(foreign_dest).unwrap().count(), 0);
}

#[test]
fn concurrent_backup_is_refused_without_overwriting_attempt_state() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let dest = root.path().join("published");
    make(&path, &dest);
    let control = control_path(&dest).unwrap();
    let state = fs::read(control.join("state.json")).unwrap();
    let lock = File::open(control.join("lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let error = create(
        &path,
        &dest,
        None,
        Duration::from_secs(5),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert!(error.to_string().contains("another backup"));
    assert_eq!(state, fs::read(control.join("state.json")).unwrap());
}

#[test]
fn publication_never_replaces_existing_directory() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("staging");
    let published = root.path().join("published");
    fs::create_dir(&staging).unwrap();
    fs::create_dir(&published).unwrap();
    fs::write(staging.join("payload"), b"new").unwrap();
    assert!(publish_directory(&staging, &published).is_err());
    assert!(staging.join("payload").exists());
    assert_eq!(fs::read_dir(published).unwrap().count(), 0);
}

fn make_keeping(path: &Path, dest: &Path, keep: usize) -> Result<Status> {
    create(
        path,
        dest,
        NonZeroUsize::new(keep),
        Duration::from_secs(5),
        Arc::new(AtomicBool::new(false)),
    )
}

#[test]
fn snapshots_accumulate_without_keep() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let dest = root.path().join("published");
    let first = make(&path, &dest).state.last_success.unwrap().snapshot;
    for _ in 0..7 {
        make(&path, &dest);
    }
    assert_eq!(status(&dest).unwrap().snapshot_directories, 8);
    verify(&first).unwrap();
}

#[test]
fn keep_removes_only_the_oldest_generated_snapshots() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let dest = root.path().join("published");
    let snapshots: Vec<_> = (0..4)
        .map(|_| make(&path, &dest).state.last_success.unwrap().snapshot)
        .collect();
    let unrelated = [
        "snapshot-1-keepme",
        "snapshot-1-staging-abc",
        "snapshot-+1-staging-abcdef",
        "notes",
    ];
    for name in unrelated {
        fs::create_dir(dest.join(name)).unwrap();
    }
    fs::write(dest.join("snapshot-1-staging-abcdef"), b"file").unwrap();
    std::os::unix::fs::symlink(&snapshots[3], dest.join("snapshot-2-staging-abcdef")).unwrap();
    // Left behind by a deletion interrupted after the rename.
    let control = control_path(&dest).unwrap();
    let leftover = control.join("expired-snapshot-0-staging-abcdef");
    fs::create_dir(&leftover).unwrap();

    let report = make_keeping(&path, &dest, 3).unwrap();
    assert!(!snapshots[0].exists());
    assert!(!snapshots[1].exists());
    for kept in [
        &snapshots[2],
        &snapshots[3],
        &report.state.last_success.unwrap().snapshot,
    ] {
        verify(kept).unwrap();
    }
    for name in unrelated {
        assert!(dest.join(name).is_dir());
    }
    assert!(dest.join("snapshot-1-staging-abcdef").is_file());
    assert!(dest.join("snapshot-2-staging-abcdef").is_symlink());
    assert!(!leftover.exists());
}

#[test]
fn new_snapshot_survives_a_clock_set_backwards() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let dest = root.path().join("published");
    make(&path, &dest);
    let future = dest.join(format!("snapshot-{}-staging-abcdef", i64::MAX));
    fs::create_dir(&future).unwrap();
    let report = make_keeping(&path, &dest, 1).unwrap();
    assert_eq!(report.snapshot_directories, 1);
    verify(&report.state.last_success.unwrap().snapshot).unwrap();
}

#[test]
fn failed_backup_deletes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let dest = root.path().join("published");
    for _ in 0..3 {
        make(&path, &dest);
    }
    assert!(
        create(
            &path,
            &dest,
            NonZeroUsize::new(1),
            Duration::ZERO,
            Arc::new(AtomicBool::new(false))
        )
        .is_err()
    );
    assert_eq!(status(&dest).unwrap().snapshot_directories, 3);
}

fn pad_source(store: &Store) {
    store.connection().execute_batch("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000) INSERT INTO events(run_id,utc_us,mono_us,kind,details) SELECT 1,1,1,'padding',hex(zeroblob(2048)) FROM n;").unwrap();
}

fn assert_interruption_preserved(dest: &Path, previous: &Path) {
    let report = status(dest).unwrap();
    assert!(
        report
            .state
            .last_error
            .unwrap()
            .contains("deadline exceeded")
    );
    assert_eq!(report.state.last_success.unwrap().snapshot, previous);
    assert_eq!(report.snapshot_directories, 1);
    assert!(
        fs::read_dir(control_path(dest).unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("staging-"))
    );
    verify(previous).unwrap();
}

#[test]
fn cancellation_after_first_copy_step_stops_before_next_step() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    let dest = root.path().join("published");
    let previous = make(&path, &dest).state.last_success.unwrap().snapshot;
    pad_source(&store);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let (started, wait_started) = std::sync::mpsc::channel();
    let (cancelled, wait_cancelled) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        if wait_started.recv_timeout(Duration::from_secs(5)).is_ok() {
            worker_stop.store(true, Ordering::Relaxed);
            cancelled.send(()).unwrap();
        }
    });
    let mut steps = 0;
    let result = create_with_progress(
        &path,
        &dest,
        None,
        Budget {
            deadline: Instant::now() + Duration::from_secs(5),
            stop,
        },
        |step| {
            steps += 1;
            if steps == 1 {
                assert_eq!(step, StepResult::More);
                started.send(()).unwrap();
                wait_cancelled.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        },
    );
    drop(started);
    worker.join().unwrap();
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(
        steps, 1,
        "cancellation must be checked before another copy step"
    );
    assert_interruption_preserved(&dest, &previous);
}

#[test]
fn deadline_expiring_after_first_copy_step_stops_before_next_step() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    let dest = root.path().join("published");
    let previous = make(&path, &dest).state.last_success.unwrap().snapshot;
    pad_source(&store);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut steps = 0;
    let result = create_with_progress(
        &path,
        &dest,
        None,
        Budget {
            deadline,
            stop: Arc::new(AtomicBool::new(false)),
        },
        |step| {
            steps += 1;
            if steps == 1 {
                assert_eq!(step, StepResult::More);
                // Expire a real deadline at a known copy boundary. No SQLite lock
                // timeout can masquerade as deadline enforcement in this test.
                thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(10),
                );
            }
        },
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("deadline exceeded")
    );
    assert_eq!(
        steps, 1,
        "deadline must be checked before another copy step"
    );
    assert_interruption_preserved(&dest, &previous);
}

#[test]
fn contended_source_fails_without_publication() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    drop(store);
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("pragma journal_mode=DELETE; begin exclusive;")
        .unwrap();
    let dest = root.path().join("published");
    let result = create(
        &path,
        &dest,
        None,
        Duration::from_secs(5),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(result.is_err());
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    writer.execute_batch("rollback;").unwrap();
}

#[test]
fn validation_failure_never_publishes_and_keeps_last_good_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    let dest = root.path().join("published");
    let first = make(&path, &dest).state.last_success.unwrap().snapshot;
    store
        .connection()
        .execute_batch("PRAGMA foreign_keys=OFF; UPDATE intervals SET run_id=999;")
        .unwrap();
    let error = create(
        &path,
        &dest,
        None,
        Duration::from_secs(5),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert!(error.to_string().contains("foreign key"));
    assert_eq!(status(&dest).unwrap().snapshot_directories, 1);
    assert!(
        fs::read_dir(control_path(&dest).unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("staging-"))
    );
    verify(&first).unwrap();
}

#[test]
fn concurrent_wal_transactions_remain_atomic_in_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    // More than one backup step, with two values committed as one transaction.
    store.connection().execute_batch("INSERT INTO events(run_id,utc_us,mono_us,kind,details) VALUES(1,1,1,'pair-a','0'),(1,1,1,'pair-b','0'); WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000) INSERT INTO events(run_id,utc_us,mono_us,kind,details) SELECT 1,1,1,'padding',hex(zeroblob(2048)) FROM n;").unwrap();
    let writer_path = path.clone();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let writer_barrier = Arc::clone(&barrier);
    let writer = thread::spawn(move || {
        let mut c = Connection::open(writer_path).unwrap();
        c.busy_timeout(Duration::from_secs(2)).unwrap();
        writer_barrier.wait();
        for value in 1..=20 {
            let tx = c.transaction().unwrap();
            tx.execute(
                "UPDATE events SET details=?1 WHERE kind in ('pair-a','pair-b')",
                [value.to_string()],
            )
            .unwrap();
            tx.commit().unwrap();
            thread::sleep(Duration::from_millis(2));
        }
    });
    barrier.wait();
    let report = make(&path, &root.path().join("published"));
    writer.join().unwrap();
    let snapshot = report.state.last_success.unwrap().snapshot;
    verify(&snapshot).unwrap();
    let c = Connection::open_with_flags(snapshot.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let values: (i64, i64) = c
        .query_row(
            "SELECT count(*),count(distinct details) FROM events WHERE kind in ('pair-a','pair-b')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(values, (2, 1));
}

#[test]
fn dangling_sidecars_are_rejected_without_following_links() {
    let root = tempfile::tempdir().unwrap();
    let (path, _store) = source(root.path());
    let snapshot = make(&path, &root.path().join("published"))
        .state
        .last_success
        .unwrap()
        .snapshot;
    let copy = root.path().join("restore");
    fs::create_dir(&copy).unwrap();
    for name in [DATABASE, MANIFEST] {
        fs::copy(snapshot.join(name), copy.join(name)).unwrap();
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = copy.join(format!("{DATABASE}{suffix}"));
        std::os::unix::fs::symlink(root.path().join("missing"), &sidecar).unwrap();
        assert!(verify(&copy).unwrap_err().to_string().contains("sidecar"));
        fs::remove_file(sidecar).unwrap();
    }
    verify(&copy).unwrap();
}

#[test]
fn snapshot_between_separate_uncommitted_updates_excludes_both() {
    let root = tempfile::tempdir().unwrap();
    let (path, store) = source(root.path());
    store.connection().execute_batch("INSERT INTO events(run_id,utc_us,mono_us,kind,details) VALUES(1,1,1,'pair-a','0'),(1,1,1,'pair-b','0');").unwrap();
    let mut writer = Connection::open(&path).unwrap();
    let tx = writer.transaction().unwrap();
    tx.execute("UPDATE events SET details='1' WHERE kind='pair-a'", [])
        .unwrap();
    let dest = root.path().join("published");
    // The writer remains between two statements throughout this backup.
    let before = make(&path, &dest).state.last_success.unwrap().snapshot;
    tx.execute("UPDATE events SET details='1' WHERE kind='pair-b'", [])
        .unwrap();
    tx.commit().unwrap();
    let after = make(&path, &dest).state.last_success.unwrap().snapshot;
    for (snapshot, expected) in [(before, "0"), (after, "1")] {
        verify(&snapshot).unwrap();
        let c =
            Connection::open_with_flags(snapshot.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let values = c
            .prepare("SELECT details FROM events WHERE kind IN ('pair-a','pair-b') ORDER BY kind")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(values, vec![expected, expected]);
    }
}
