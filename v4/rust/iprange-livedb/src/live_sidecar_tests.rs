use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::live_namespace::{create_private_for_test, sync_parent};
use crate::mapping::test_support as file_io;

struct TestFiles {
    main: PathBuf,
    extra: Vec<PathBuf>,
}

impl TestFiles {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self {
            main: std::env::temp_dir().join(format!(
                "iprange-v4-sidecar-{label}-{}-{unique}",
                std::process::id()
            )),
            extra: Vec::new(),
        }
    }

    fn create_main(&self) {
        create_private_for_test(&self.main).unwrap();
    }

    fn sidecar(&self) -> PathBuf {
        path::canonical_sidecar(&self.main).unwrap()
    }

    fn track(&mut self, path: PathBuf) {
        self.extra.push(path);
    }
}

impl Drop for TestFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.main);
        let _ = fs::remove_file(self.sidecar());
        for path in &self.extra {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_ready(files: &TestFiles, capacity: u32) -> Sidecar {
    files.create_main();
    let sidecar = Sidecar::create(&files.main, [1; 16], [2; 16], capacity).unwrap();
    sidecar.publish_ready().unwrap();
    sidecar
}

fn release_reader(sidecar: &Sidecar, slot: u32) {
    sidecar.clear_reader(slot).unwrap();
    sidecar.unlock_reader(slot).unwrap();
}

#[test]
fn ready_sidecar_reopens_with_exact_binding() {
    let files = TestFiles::new("open");
    let sidecar = create_ready(&files, 7);

    let reopened = Sidecar::open(&files.main, [1; 16]).unwrap();
    assert_eq!(reopened.header.capacity, 7);
    assert_eq!(reopened.header.sidecar_id, [2; 16]);
    reopened.verify_path().unwrap();
    drop(sidecar);

    assert!(matches!(
        Sidecar::open(&files.main, [3; 16]),
        Err(Error::WrongMode(_))
    ));
}

#[test]
fn creating_and_malformed_sidecars_are_rejected() {
    let files = TestFiles::new("malformed");
    files.create_main();
    let sidecar = Sidecar::create(&files.main, [1; 16], [2; 16], 2).unwrap();
    assert!(matches!(
        Sidecar::open(&files.main, [1; 16]),
        Err(Error::WrongState(_))
    ));

    sidecar.publish_ready().unwrap();
    let file = sidecar.file.try_clone().unwrap();
    drop(sidecar);
    file.set_len(PAGE_SIZE as u64).unwrap();
    assert!(matches!(
        Sidecar::open(&files.main, [1; 16]),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn one_writer_owns_the_database() {
    let files = TestFiles::new("writer");
    let first = create_ready(&files, 2);
    let second = Sidecar::open(&files.main, [1; 16]).unwrap();

    first.claim_writer().unwrap();
    assert!(matches!(second.claim_writer(), Err(Error::WriterBusy)));
    first.release_writer().unwrap();
    drop(first);
    second.claim_writer().unwrap();
}

#[test]
fn reader_slots_report_capacity_scan_and_reuse() {
    let files = TestFiles::new("readers");
    let scanner = create_ready(&files, 2);
    let first = Sidecar::open(&files.main, [1; 16]).unwrap();
    let second = Sidecar::open(&files.main, [1; 16]).unwrap();
    let exhausted = Sidecar::open(&files.main, [1; 16]).unwrap();

    let first_slot = first.claim_reader(7).unwrap();
    let second_slot = second.claim_reader(11).unwrap();
    assert_ne!(first_slot, second_slot);
    assert!(matches!(
        exhausted.claim_reader(13),
        Err(Error::ReaderCapacityExhausted)
    ));

    let mut active = Vec::new();
    scanner
        .scan_readers(|txn| {
            active.push(txn);
            Ok(())
        })
        .unwrap();
    active.sort_unstable();
    assert_eq!(active, [7, 11]);

    release_reader(&first, first_slot);
    let reused = exhausted.claim_reader(13).unwrap();
    assert_eq!(reused, first_slot);
    release_reader(&exhausted, reused);
    release_reader(&second, second_slot);
}

#[test]
fn stale_slot_bytes_are_cleared_before_reuse() {
    let files = TestFiles::new("stale");
    let sidecar = create_ready(&files, 1);
    let offset = slot_offset(0).unwrap();
    file_io::write_exact_at(&sidecar.file, &[0x5a; SLOT_SIZE as usize], offset).unwrap();

    sidecar.scan_readers(|_| unreachable!()).unwrap();
    let mut slot = [0xff; SLOT_SIZE as usize];
    file_io::read_exact_at(&sidecar.file, &mut slot, offset).unwrap();
    assert_eq!(slot, [0; SLOT_SIZE as usize]);
}

#[test]
fn malformed_or_future_active_slots_fail_closed() {
    let files = TestFiles::new("active-malformed");
    let scanner = create_ready(&files, 1);
    let owner = Sidecar::open(&files.main, [1; 16]).unwrap();
    let slot = owner.claim_reader(7).unwrap();
    let offset = slot_offset(slot).unwrap();

    file_io::write_exact_at(&owner.file, &[0x5a; SLOT_SIZE as usize], offset).unwrap();
    assert!(matches!(scanner.scan_at_most(7), Err(Error::Corrupt(_))));

    release_reader(&owner, slot);
    let slot = owner.claim_reader(8).unwrap();
    assert!(matches!(scanner.scan_at_most(7), Err(Error::Corrupt(_))));
    release_reader(&owner, slot);
}

#[test]
fn read_only_capacity_inspection_checks_cancellation_per_slot() {
    let files = TestFiles::new("inspect-cancel");
    let sidecar = create_ready(&files, 64);
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&polls);
    let cancellation = CancellationToken::from_poll(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst) >= 8
    }));

    assert!(matches!(
        sidecar.inspect_at_most_cancellable(1, &cancellation),
        Err(Error::Cancelled)
    ));
    assert!(polls.load(Ordering::SeqCst) < 64);
}

#[test]
fn replacement_at_the_canonical_path_is_detected() {
    let mut files = TestFiles::new("replace");
    let sidecar = create_ready(&files, 1);
    let old = files.sidecar().with_extension("readers.old");
    fs::rename(files.sidecar(), &old).unwrap();
    files.track(old);
    create_private_for_test(&files.sidecar()).unwrap();

    assert!(matches!(sidecar.verify_path(), Err(Error::WrongMode(_))));
}

#[test]
fn symlinks_are_not_followed() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let mut files = TestFiles::new("symlink");
        files.create_main();
        let target = files.main.with_extension("target");
        create_private_for_test(&target).unwrap();
        files.track(target.clone());
        symlink(&target, files.sidecar()).unwrap();

        let result = Sidecar::open(&files.main, [1; 16]);
        assert!(matches!(result, Err(Error::WrongMode(_))));
    }
}

#[test]
fn sidecar_path_has_a_parent_for_durability_sync() {
    let files = TestFiles::new("parent-sync");
    let sidecar = create_ready(&files, 1);
    sync_parent(Path::new(&sidecar.path)).unwrap();
}

#[test]
fn completion_is_optional_and_bound_to_the_exact_pair_and_header() {
    let files = TestFiles::new("completion");
    let sidecar = create_ready(&files, 2);
    let prefix = header::sidecar_length(2).unwrap();
    let main = live_namespace::open_rw(&files.main).unwrap();
    main.set_len(PAGE_SIZE as u64).unwrap();
    let id = live_namespace::identity(&main).unwrap();
    let mut map = Mapping::read_write(main, PAGE_SIZE as u64).unwrap();
    let check = |s: &Sidecar, map: &Mapping| s.confirmed(id, map.page(0, 1).unwrap()).unwrap();
    sidecar.lock_gate(Mode::Exclusive).unwrap();
    assert!(!check(&sidecar, &map));
    sidecar.confirm(id, map.page(0, 1).unwrap()).unwrap();
    assert!(check(&sidecar, &map));
    assert!(!sidecar
        .confirmed(sidecar.identity, map.page(0, 1).unwrap())
        .unwrap());
    for offset in [32, 48, 56, 72, 252, 272] {
        map.page_mut(0, 1).unwrap().set_byte(offset, 1).unwrap();
        assert!(!check(&sidecar, &map));
        map.page_mut(0, 1).unwrap().set_byte(offset, 0).unwrap();
    }
    let digest = sidecar.completion(id, map.page(0, 1).unwrap());
    for (n, b) in digest.iter().enumerate() {
        let offset = prefix + n as u64;
        sidecar
            .mapping_guard()
            .unwrap()
            .as_mut()
            .unwrap()
            .bytes_mut(offset, 1)
            .unwrap()
            .write(0, &[b ^ 1])
            .unwrap();
        assert!(!check(&sidecar, &map));
        sidecar.confirm(id, map.page(0, 1).unwrap()).unwrap();
    }
    sidecar.unlock_gate().unwrap();
    drop(sidecar);
    let file = live_namespace::open_rw(&files.sidecar()).unwrap();
    file.set_len(prefix + 1).unwrap();
    assert!(Sidecar::open(&files.main, [1; 16]).is_err());
    file.set_len(prefix).unwrap();
    let legacy = Sidecar::open(&files.main, [1; 16]).unwrap();
    legacy.lock_gate(Mode::Exclusive).unwrap();
    legacy.confirm(id, map.page(0, 1).unwrap()).unwrap();
    assert!(!check(&legacy, &map));
    assert_eq!(file.metadata().unwrap().len(), prefix);
    legacy.unlock_gate().unwrap();
}
