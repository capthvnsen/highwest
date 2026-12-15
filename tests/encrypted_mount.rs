//! HighWest on an encrypted mount. Run by scripts/test-encrypted-mount.sh against a gocryptfs
//! mount like one a host would provide; ignored in the ordinary test run.

use highwest::db;
use std::io::Write;
use std::path::{Path, PathBuf};

/// HW_MOUNT_DIR, checked to be the gocryptfs mount itself, so a failed propagation can never
/// leave these tests passing on the plain folder underneath.
fn mount() -> PathBuf {
    let dir = std::env::var("HW_MOUNT_DIR").expect("HW_MOUNT_DIR");
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
    let fuse = mounts.lines().any(|l| {
        let f: Vec<&str> = l.split(' ').collect();
        f.get(1) == Some(&dir.as_str()) && f.get(2) == Some(&"fuse.gocryptfs")
    });
    assert!(fuse, "{dir} is not the gocryptfs mount");
    PathBuf::from(dir)
}

fn acks() -> PathBuf {
    PathBuf::from(std::env::var("HW_ACKS").expect("HW_ACKS"))
}

fn assert_no_shm(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        assert!(
            !name.ends_with("-shm"),
            "shared-memory file {name} on the mount"
        );
    }
}

fn open(path: &Path) -> rusqlite::Connection {
    let mut c = db::open(path).unwrap();
    db::migrate(&mut c, path, db::MIGRATIONS).unwrap();
    let mode: String = c
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    let lock: String = c
        .query_row("PRAGMA locking_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        (mode.as_str(), lock.as_str()),
        ("wal", "exclusive"),
        "database settings not in force on the mount"
    );
    c
}

fn written(c: &rusqlite::Connection) -> i64 {
    c.query_row(
        "SELECT count(*) FROM contacts WHERE first_name LIKE 'w%'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
#[ignore]
fn mount_pragmas() {
    let dir = mount().join("pragmas");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("highwest.db");
    let mut c = open(&path);
    let tx = c.transaction().unwrap();
    for i in 0..1_000 {
        tx.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES (?1, 'manual', 1, 1)", [format!("p{i}")]).unwrap();
    }
    tx.commit().unwrap();
    for i in 0..100 {
        c.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES (?1, 'manual', 1, 1)", [format!("q{i}")]).unwrap();
    }
    assert!(dir.join("highwest.db-wal").exists());
    assert_no_shm(&dir);

    // The exclusive lock holds on the mount: a second opener is refused.
    let other = rusqlite::Connection::open(&path).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    let refused = other.query_row("SELECT count(*) FROM contacts", [], |r| r.get::<_, i64>(0));
    assert!(format!("{refused:?}").contains("locked"), "{refused:?}");
    drop(other);

    drop(c);
    let c = open(&path);
    let n: i64 = c
        .query_row("SELECT count(*) FROM contacts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1_100);
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    assert_no_shm(&dir);
    println!(
        "MOUNT pragmas: wal, exclusive, no -shm, second opener refused, 1100 rows after reopen"
    );
}

/// Writes one row per transaction until killed, recording each committed total in HW_ACKS.
#[test]
#[ignore]
fn mount_writer() {
    let path = mount().join("highwest.db");
    let c = open(&path);
    let mut n = written(&c);
    let mut log = std::fs::File::create(acks()).unwrap();
    loop {
        c.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES (?1, 'manual', 1, 1)", [format!("w{n}")]).unwrap();
        n += 1;
        writeln!(log, "{n}").unwrap();
    }
}

/// After a kill: the database opens with the same settings, is intact, and holds every acknowledged row.
#[test]
#[ignore]
fn mount_after_kill() {
    let acked: i64 = std::fs::read_to_string(acks())
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .parse()
        .unwrap();
    let path = mount().join("highwest.db");
    let c = open(&path);
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    let n = written(&c);
    // A kill between a commit and its acknowledgement leaves one more row than acknowledged.
    assert!(
        n == acked || n == acked + 1,
        "{acked} acknowledged, {n} found"
    );
    assert_no_shm(&mount());
    println!("MOUNT after kill: {acked} acknowledged, {n} rows, integrity ok, wal, no -shm");
}
