use std::cell::RefCell;
use std::fs;

use windows::Win32::Foundation::{E_ABORT, E_INVALIDARG};

use super::*;

const PSO: &str = "0123456789abcdef0123456789abcdef";
const A: WindowsIdentity = WindowsIdentity {
    adapter: [0xA1; 32],
    driver: 10,
    pix: false,
};
const BLOB_A: &[u8] = b"driver blob made by A";
const BLOB_B: &[u8] = b"driver blob made by B";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // The clock alone is not enough: tests that start on other threads
        // in the same tick got one folder, and the first to end deleted it
        // under the others (a blob read back as compiled). The count makes
        // each name this process's own.
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("larp-pso-test-{}-{nonce}-{seq}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Tests run on many threads, and each `Scratch` has to be its own: two
/// tests that start in the same clock tick must not share (and then delete)
/// one folder.
#[test]
fn scratch_folders_made_at_once_on_many_threads_are_all_different() {
    const THREADS: usize = 16;
    for _ in 0..50 {
        let start = std::sync::Barrier::new(THREADS);
        let paths: Vec<PathBuf> = std::thread::scope(|s| {
            let made: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        let scratch = Scratch::new();
                        let path = scratch.0.clone();
                        std::mem::forget(scratch);
                        path
                    })
                })
                .collect();
            made.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let mut unique = paths.clone();
        unique.sort();
        unique.dedup();
        for path in &unique {
            let _ = fs::remove_dir_all(path);
        }
        assert_eq!(unique.len(), paths.len(), "two scratch folders got one name");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call<T> {
    Accepted(T),
    Rejected(T),
    Compiled,
}

#[derive(Default)]
struct Driver(RefCell<Vec<Call<Vec<u8>>>>);

impl Driver {
    fn request(&self, store: &Store, own: &[u8], warmup: bool) -> bool {
        let (result, skipped) = unless_on_disk(warmup, || {
            pipeline_in(
                Some(store),
                PSO,
                "graphics",
                |cached| {
                    let mut calls = self.0.borrow_mut();
                    match cached {
                        Some(cached) if cached == own => {
                            calls.push(Call::Accepted(cached.to_vec()))
                        }
                        Some(cached) => {
                            calls.push(Call::Rejected(cached.to_vec()));
                            return Err(E_INVALIDARG.into());
                        }
                        None => calls.push(Call::Compiled),
                    }
                    Ok(Arc::<[u8]>::from(own))
                },
                |pso| Ok(pso.clone()),
            )
        });
        if skipped {
            assert_eq!(result.unwrap_err().code(), E_ABORT);
        } else {
            assert_eq!(&*result.unwrap(), own);
        }
        skipped
    }

    fn assert_calls(&self, expected: &[Call<&[u8]>]) {
        let calls = self.0.take();
        let actual: Vec<_> = calls
            .iter()
            .map(|call| match call {
                Call::Accepted(blob) => Call::Accepted(blob.as_slice()),
                Call::Rejected(blob) => Call::Rejected(blob.as_slice()),
                Call::Compiled => Call::Compiled,
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

/// The in-process retention cap tests give their stores: the default's,
/// whatever `LARP_PIPELINE_BLOBS_MEMORY_MB` says in the environment.
const CAP: u64 = RETAINED_MB_DEFAULT << 20;

fn disk(root: &Path, identity: WindowsIdentity) -> Store {
    Store::new(root, Scope::NativeWindows(Some(identity)), CAP)
}

fn await_pending_drain(store: &Store) {
    let began = Instant::now();
    while !store.pending.lock().unwrap().is_empty() {
        assert!(
            began.elapsed() < HANG_GUARD,
            "the writer still had pending blobs for {:?} after {HANG_GUARD:?}",
            store.entries
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until the writer has finished with every entry `store` gave it
/// (it takes each off `store.pending` once written, or once its write
/// failed), then asserts that `name` is persisted in the packfile store.
fn await_persistence_for(store: &Store, blob_name: &str, blob: &[u8]) {
    await_pending_drain(store);
    let entries = store.entries.as_deref().unwrap();
    assert!(
        entries.join("pack-0000.idx").is_file() && entries.join("pack-0000.bin").is_file(),
        "packfile files missing in {entries:?}"
    );
    assert!(store.on_disk(blob_name), "entry missing from index: {blob_name}");
    assert!(
        matches!(read(store, blob_name), Found::Blob(ref actual) if &**actual == blob),
        "entry did not round-trip from store: {blob_name}"
    );
}

fn await_persistence(store: &Store, blob: &[u8]) {
    await_persistence_for(store, PSO, blob);
}

#[test]
fn resident_warmup_materializes_a_graphics_blob_that_default_warmup_skips() {
    use super::super::make::Pending;

    let scratch = Scratch::new();
    let driver = Driver::default();
    let first_run = disk(&scratch.0, A);
    assert!(!driver.request(&first_run, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&first_run, BLOB_A);
    drop(first_run);

    let store = disk(&scratch.0, A);
    let default = Pending::new(Vec::new(), None);
    assert!(driver.request(&store, BLOB_A, default.needs_blob_only(false)));
    driver.assert_calls(&[]);
    assert!(default.release_if_unasked(false));

    let resident = Pending::new(Vec::new(), None);
    assert!(!driver.request(&store, BLOB_A, resident.needs_blob_only(true)));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert!(!resident.release_if_unasked(true));
}

fn a_b_a(identity_b: WindowsIdentity) {
    let scratch = Scratch::new();
    let driver = Driver::default();

    let a = disk(&scratch.0, A);
    assert!(
        !driver.request(&a, BLOB_A, true),
        "A's initial warmup must miss"
    );
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let b = disk(&scratch.0, identity_b);
    assert!(
        !b.on_disk(PSO),
        "A's on-disk blob must not be a warmup hit for B"
    );
    assert!(!driver.request(&b, BLOB_B, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&b, BLOB_B);
    drop(b);

    // Reopen with empty in-memory queues. Both entries must survive on disk.
    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    for (store, blob) in [(&a, BLOB_A), (&b, BLOB_B)] {
        assert!(
            driver.request(store, blob, true),
            "warmup must find this configuration's file"
        );
        driver.assert_calls(&[]);
        assert!(!driver.request(store, blob, false));
        driver.assert_calls(&[Call::Accepted(blob)]);
    }
}

#[test]
fn adapter_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity {
        adapter: [0xB2; 32],
        ..A
    });
}

#[test]
fn driver_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { driver: 20, ..A });
}

#[test]
fn pix_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { pix: true, ..A });
}

#[test]
fn legacy_windows_blobs_are_ignored_and_incomplete_identity_reuses_only_memory() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let legacy_blobs = [
        ("blobs", b"legacy default blob".as_slice()),
        ("blobs-pix", b"legacy PIX blob".as_slice()),
    ];
    for (folder, blob) in legacy_blobs {
        write_loose(&scratch.0.join(folder), PSO, blob, false);
    }

    let memory = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(memory.entries.is_none());
    assert!(!driver.request(&memory, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(driver.request(&memory, BLOB_A, true));
    assert!(!driver.request(&memory, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    drop(memory);

    let next_process = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(!next_process.on_disk(PSO));
    assert_eq!(
        fs::read_dir(&scratch.0).unwrap().count(),
        legacy_blobs.len()
    );
    assert!(!driver.request(&next_process, BLOB_B, false));
    driver.assert_calls(&[Call::Compiled]);

    for pix in [false, true] {
        let store = disk(&scratch.0, WindowsIdentity { pix, ..A });
        assert!(!driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, BLOB_A);
    }
    for (folder, blob) in legacy_blobs {
        assert_eq!(
            fs::read(path_of(&scratch.0.join(folder), PSO)).unwrap(),
            [header(blob).as_slice(), blob].concat()
        );
    }
}

#[test]
fn corrupt_or_refused_blob_is_repaired_once_and_other_scope_stays_warm() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let identity_b = WindowsIdentity { driver: 20, ..A };
    for (identity, blob) in [(A, BLOB_A), (identity_b, BLOB_B)] {
        let store = disk(&scratch.0, identity);
        driver.request(&store, blob, false);
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, blob);
    }

    // A damaged legacy loose file is rejected by checksum before calling the
    // driver and repaired into the active packfile segment.
    let loose_id = WindowsIdentity { driver: 30, ..A };
    let loose_store = disk(&scratch.0, loose_id);
    let loose_dir = loose_store.entries.clone().unwrap();
    drop(loose_store);
    write_loose(&loose_dir, PSO, BLOB_A, false);
    let loose_path = path_of(&loose_dir, PSO);
    let mut broken = fs::read(&loose_path).unwrap();
    broken[HEADER] ^= 1;
    fs::write(&loose_path, broken).unwrap();
    let loose_store = disk(&scratch.0, loose_id);
    assert!(
        loose_store.on_disk(PSO),
        "prewarm still sees the loose file of the expected size"
    );
    driver.request(&loose_store, BLOB_A, false);
    driver.assert_calls(&[Call::Compiled]); // The failed checksum stopped the driver call.
    await_persistence(&loose_store, BLOB_A);
    drop(loose_store);

    let loose_store = disk(&scratch.0, loose_id);
    driver.request(&loose_store, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    drop(loose_store);

    // An incompatible packfile entry refused by the driver is compiled anew
    // and replaced in the packfile while other scopes stay warm.
    let incompatible = b"intact blob the test driver will reject";
    let a = disk(&scratch.0, A);
    a.pack
        .as_ref()
        .unwrap()
        .write(pack::hex16(PSO).unwrap(), incompatible, true)
        .unwrap();
    drop(a);

    let a = disk(&scratch.0, A);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Rejected(incompatible), Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    driver.request(&a, BLOB_A, false);
    driver.request(&b, BLOB_B, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A), Call::Accepted(BLOB_B)]);
}

#[test]
fn wine_preserves_existing_blob_paths_and_reads() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let build = "0123456789abcdef";
    for (pix, vkd3d, folder) in [
        (false, None, "blobs"),
        (false, Some(build), "blobs-0123456789abcdef"),
        (true, Some(build), "blobs-pix"),
    ] {
        let legacy = scratch.0.join(folder);
        write_loose(&legacy, PSO, BLOB_A, false);
        let store = Store::new(&scratch.0, Scope::Wine { pix, vkd3d }, CAP);
        assert_eq!(store.entries.as_deref(), Some(legacy.as_path()));
        assert!(driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[]);
        driver.request(&store, BLOB_A, false);
        driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    }
}

fn retained_names(retained: &Retained) -> Vec<&str> {
    retained.order.iter().map(|(name, _)| name.as_str()).collect()
}

/// The ledger matches the map: the same names, and bytes the sum of both.
fn assert_ledger(map: &HashMap<String, Arc<[u8]>>, retained: &Retained) {
    let mut names = retained_names(retained);
    names.sort_unstable();
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(names, keys);
    let ledger: u64 = retained.order.iter().map(|(_, len)| *len as u64).sum();
    let held: u64 = map.values().map(|blob| blob.len() as u64).sum();
    assert_eq!(retained.bytes, ledger);
    assert_eq!(retained.bytes, held);
}

fn blob(len: usize) -> Arc<[u8]> {
    vec![0xAB; len].into()
}

#[test]
fn retained_blobs_evict_oldest_first_within_the_cap() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "b"]);
    assert_eq!(retained.bytes, 8);
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["b", "c"]);
    assert!(!map.contains_key("a"));
    assert_ledger(&map, &retained);
    // Exactly at the cap stays.
    retain(&mut map, &mut retained, "d", blob(2), 10);
    assert_eq!(retained_names(&retained), ["b", "c", "d"]);
    assert_eq!(retained.bytes, 10);
    // One that needs two evicted.
    retain(&mut map, &mut retained, "e", blob(7), 10);
    assert_eq!(retained_names(&retained), ["d", "e"]);
    assert_eq!(retained.bytes, 9);
    assert_ledger(&map, &retained);
}

#[test]
fn a_retained_blob_replaced_is_counted_once_and_as_the_newest() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    let replacement = blob(3);
    retain(&mut map, &mut retained, "a", replacement.clone(), 10);
    assert_eq!(retained_names(&retained), ["b", "a"]);
    assert_eq!(retained.bytes, 7);
    assert!(Arc::ptr_eq(&map["a"], &replacement));
    assert_ledger(&map, &retained);
    // The oldest is now "b", not the replaced "a".
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_ledger(&map, &retained);
    // The same name again and again never drifts.
    for len in [1, 5, 2, 6] {
        retain(&mut map, &mut retained, "c", blob(len), 10);
        assert_ledger(&map, &retained);
    }
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_eq!(retained.bytes, 9);
}

#[test]
fn a_blob_over_the_cap_is_not_retained_and_drops_the_one_it_replaces() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "big", blob(11), 10);
    assert_eq!(retained_names(&retained), ["a"]);
    assert!(!map.contains_key("big"));
    // A refused blob's replacement too large: the refused one goes as well.
    retain(&mut map, &mut retained, "a", blob(11), 10);
    assert!(map.is_empty());
    assert_eq!(retained.bytes, 0);
    assert_ledger(&map, &retained);
}

#[test]
fn a_cap_of_zero_retains_nothing() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 0);
    retain(&mut map, &mut retained, "empty", blob(0), 0);
    assert!(map.is_empty());
    assert!(retained.order.is_empty());
    assert_eq!(retained.bytes, 0);
}

/// The cap a store is given is the one it keeps to, whatever the
/// environment says (`retained_cap_now` is read only for the run's store):
/// with 0, a store without a folder reuses nothing, and with room, the same
/// store reuses its blob.
#[test]
fn a_process_store_keeps_to_the_cap_it_is_given() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let none = Store::new(&scratch.0, Scope::NativeWindows(None), 0);
    assert!(none.entries.is_none());
    for _ in 0..2 {
        assert!(!driver.request(&none, BLOB_A, true), "nothing retained to pass over for");
        driver.assert_calls(&[Call::Compiled]);
        assert!(!none.on_disk(PSO));
    }
    assert!(none.pending.lock().unwrap().is_empty());

    let room = Store::new(&scratch.0, Scope::NativeWindows(None), BLOB_A.len() as u64);
    assert!(!driver.request(&room, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(room.on_disk(PSO));
    assert!(driver.request(&room, BLOB_A, true), "retained: passed over");
    assert!(!driver.request(&room, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
}

#[test]
fn retained_cap_reads_megabytes_with_a_default() {
    assert_eq!(retained_cap(None), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some("not a number")), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some(" 16 ")), 16 << 20);
    assert_eq!(retained_cap(Some("0")), 0);
    assert_eq!(retained_cap(Some(&u64::MAX.to_string())), u64::MAX);
}

#[test]
fn pipeline_blobs_switch_turns_off_only_on_zero_or_off() {
    assert!(blobs_switch(None));
    assert!(blobs_switch(Some("1")));
    assert!(blobs_switch(Some("")));
    assert!(!blobs_switch(Some("0")));
    assert!(!blobs_switch(Some(" 0 ")));
    assert!(!blobs_switch(Some("OFF")));
}

/// The only user of [`in_play`] among the tests, so no other test writes
/// these counters.
#[test]
fn in_play_splits_creations_from_their_blob_and_compiled() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let driver = Driver::default();
    let (before_from_blob, before_compiled) = in_play_counts();

    // No entry yet: compiled without one, its blob kept for the next.
    in_play(|| driver.request(&store, BLOB_A, false));
    // The kept blob: created from it.
    in_play(|| driver.request(&store, BLOB_A, false));
    driver.assert_calls(&[Call::Compiled, Call::Accepted(BLOB_A)]);

    let (from_blob, compiled) = in_play_counts();
    assert_eq!(compiled.n, before_compiled.n + 1);
    assert_eq!(from_blob.n, before_from_blob.n + 1);
    assert!(compiled.total_ms >= before_compiled.total_ms);
    assert!(from_blob.total_ms >= before_from_blob.total_ms);

    // Outside `in_play` a creation is not counted.
    driver.request(&store, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert_eq!(in_play_counts(), (from_blob, compiled));
}

/// How long the writer may take to finish a store's entries before the
/// test calls it hung. Only a guard against a hang: the writer is one
/// thread below normal priority behind every test's entries, which a
/// loaded runner has taken more than 5 s to reach, so no test asserts how
/// soon an entry is written.
const HANG_GUARD: Duration = Duration::from_secs(120);

fn pso_named(tag: &[u8]) -> String {
    name("compute", tag, &[tag], "")
}

fn pipeline_store_write(store: &Store, blob_name: &str, payload: &[u8]) {
    let res = pipeline_in(
        Some(store),
        blob_name,
        "compute",
        |cached| {
            assert!(cached.is_none(), "unexpected cached hit for {blob_name}");
            Ok(Arc::<[u8]>::from(payload))
        },
        |pso| Ok(pso.clone()),
    );
    assert_eq!(&*res.unwrap(), payload);
}

#[test]
fn packfile_write_reopen_has_and_read_round_trip() {
    let scratch = Scratch::new();
    let name1 = pso_named(b"pack-rt-1");
    let name2 = pso_named(b"pack-rt-2");
    let name3 = pso_named(b"pack-rt-3");
    let missing = pso_named(b"pack-missing");
    let data1 = b"first compiled PSO payload with non-16 length";
    let data2 = vec![0x5Au8; 4096 + 7];
    let data3 = b"appended while earlier segment slice is mapped";

    let store = disk(&scratch.0, A);
    pipeline_store_write(&store, &name1, data1);
    pipeline_store_write(&store, &name2, &data2);
    await_persistence_for(&store, &name1, data1);
    await_persistence_for(&store, &name2, &data2);

    let entries = store.entries.as_deref().unwrap();
    assert!(!path_of(entries, &name1).exists(), "must not create loose shard files");
    assert!(!path_of(entries, &name2).exists(), "must not create loose shard files");
    drop(store);

    // Reopen fresh store: both blobs must be present and mapped on Windows.
    let reopened = disk(&scratch.0, A);
    assert!(reopened.on_disk(&name1));
    assert!(reopened.on_disk(&name2));
    assert!(!reopened.on_disk(&missing));

    let read1 = match read(&reopened, &name1) {
        Found::Blob(b) => b,
        _ => panic!("expected blob 1 on reopen"),
    };
    let read2 = match read(&reopened, &name2) {
        Found::Blob(b) => b,
        _ => panic!("expected blob 2 on reopen"),
    };
    assert_eq!(&*read1, data1);
    assert_eq!(&*read2, data2.as_slice());
    #[cfg(windows)]
    {
        assert!(read1.is_mapped(), "reopened segment must serve via MapViewOfFile");
        assert!(read2.is_mapped(), "reopened segment must serve via MapViewOfFile");
    }

    // Append another blob into the reopened active segment while read1/read2 are mapped.
    pipeline_store_write(&reopened, &name3, data3);
    await_persistence_for(&reopened, &name3, data3);
    assert_eq!(&*read1, data1);
    assert!(reopened.on_disk(&name3));
    let read3 = match read(&reopened, &name3) {
        Found::Blob(b) => b,
        _ => panic!("expected newly appended blob 3"),
    };
    assert_eq!(&*read3, data3);
    drop(read1);
    drop(read2);
    drop(read3);
    drop(reopened);

    // Third reopen: all three blobs are present and mapped.
    let final_store = disk(&scratch.0, A);
    for (blob_name, expected) in [
        (&name1, data1.as_slice()),
        (&name2, data2.as_slice()),
        (&name3, data3.as_slice()),
    ] {
        assert!(final_store.on_disk(blob_name));
        let got = match read(&final_store, blob_name) {
            Found::Blob(b) => b,
            _ => panic!("expected {blob_name} on final reopen"),
        };
        assert_eq!(&*got, expected);
        #[cfg(windows)]
        assert!(got.is_mapped());
    }
}

#[test]
fn packfile_torn_tail_recovery_truncates_corrupt_tails_and_recovers_valid_blobs() {
    use std::io::Write;

    let scratch = Scratch::new();
    let name1 = pso_named(b"torn-1");
    let name2 = pso_named(b"torn-2");
    let name3 = pso_named(b"torn-3");
    let data1 = b"valid blob one";
    let data2 = b"valid blob two with more bytes";
    let data3 = b"valid blob three appended after recovery";

    let store = disk(&scratch.0, A);
    pipeline_store_write(&store, &name1, data1);
    pipeline_store_write(&store, &name2, data2);
    await_persistence_for(&store, &name1, data1);
    await_persistence_for(&store, &name2, data2);
    let entries = store.entries.clone().unwrap();
    drop(store);

    let bin_path = entries.join("pack-0000.bin");
    let idx_path = entries.join("pack-0000.idx");
    let clean_bin_len = fs::metadata(&bin_path).unwrap().len();
    let clean_idx_len = fs::metadata(&idx_path).unwrap().len();

    // Case 1: torn trailing bytes appended to data file only.
    fs::OpenOptions::new()
        .append(true)
        .open(&bin_path)
        .unwrap()
        .write_all(b"PKR1partial_torn_record_bytes")
        .unwrap();
    assert!(fs::metadata(&bin_path).unwrap().len() > clean_bin_len);
    {
        let recovered = disk(&scratch.0, A);
        assert_eq!(fs::metadata(&bin_path).unwrap().len(), clean_bin_len);
        assert_eq!(fs::metadata(&idx_path).unwrap().len(), clean_idx_len);
        assert!(matches!(read(&recovered, &name1), Found::Blob(ref b) if &**b == data1));
        assert!(matches!(read(&recovered, &name2), Found::Blob(ref b) if &**b == data2));
    }

    // Case 2: torn partial index record appended to index file only.
    fs::OpenOptions::new()
        .append(true)
        .open(&idx_path)
        .unwrap()
        .write_all(&[0xAB; 19])
        .unwrap();
    assert!(fs::metadata(&idx_path).unwrap().len() > clean_idx_len);
    {
        let recovered = disk(&scratch.0, A);
        assert_eq!(fs::metadata(&bin_path).unwrap().len(), clean_bin_len);
        assert_eq!(fs::metadata(&idx_path).unwrap().len(), clean_idx_len);
        assert!(matches!(read(&recovered, &name1), Found::Blob(ref b) if &**b == data1));
        assert!(matches!(read(&recovered, &name2), Found::Blob(ref b) if &**b == data2));
    }

    // Case 3: full corrupt index record pointing past EOF + trailing garbage in .bin.
    {
        let mut idx_f = fs::OpenOptions::new().append(true).open(&idx_path).unwrap();
        idx_f.write_all(&[0x42; 40]).unwrap();
        let mut bin_f = fs::OpenOptions::new().append(true).open(&bin_path).unwrap();
        bin_f.write_all(&[0u8; 64]).unwrap();
    }
    {
        let recovered = disk(&scratch.0, A);
        assert_eq!(fs::metadata(&bin_path).unwrap().len(), clean_bin_len);
        assert_eq!(fs::metadata(&idx_path).unwrap().len(), clean_idx_len);
        assert!(recovered.on_disk(&name1));
        assert!(recovered.on_disk(&name2));
        assert!(!recovered.on_disk(&name3));

        // Subsequent writes continue appending cleanly after truncation.
        pipeline_store_write(&recovered, &name3, data3);
        await_persistence_for(&recovered, &name3, data3);
    }

    let final_store = disk(&scratch.0, A);
    assert!(matches!(read(&final_store, &name1), Found::Blob(ref b) if &**b == data1));
    assert!(matches!(read(&final_store, &name2), Found::Blob(ref b) if &**b == data2));
    assert!(matches!(read(&final_store, &name3), Found::Blob(ref b) if &**b == data3));
}

#[test]
fn packfile_falls_back_to_preexisting_loose_blob_and_migrates_repairs() {
    let scratch = Scratch::new();
    let loose_good = pso_named(b"loose-good");
    let loose_bad = pso_named(b"loose-bad");
    let packed_new = pso_named(b"packed-new");

    let initial = disk(&scratch.0, A);
    let entries_dir = initial.entries.clone().unwrap();
    drop(initial);

    // Pre-populate legacy 256-subdir loose blobs inside the scoped folder.
    write_loose(&entries_dir, &loose_good, BLOB_A, false);
    write_loose(&entries_dir, &loose_bad, BLOB_B, false);
    let bad_path = path_of(&entries_dir, &loose_bad);
    let mut bad_bytes = fs::read(&bad_path).unwrap();
    bad_bytes[HEADER] ^= 0xFF;
    fs::write(&bad_path, bad_bytes).unwrap();

    // Opening should serve the good loose blob without creating any packfile yet.
    let store = disk(&scratch.0, A);
    assert!(store.on_disk(&loose_good));
    assert!(!entries_dir.join("pack-0000.bin").exists());
    assert!(matches!(read(&store, &loose_good), Found::Blob(ref b) if &**b == BLOB_A));

    // A new blob writes into the packfile while the good loose blob stays readable.
    pipeline_store_write(&store, &packed_new, b"new packed blob");
    await_persistence_for(&store, &packed_new, b"new packed blob");
    assert!(matches!(read(&store, &loose_good), Found::Blob(ref b) if &**b == BLOB_A));

    // Damaged loose blob is repaired into the packfile.
    assert!(matches!(read(&store, &loose_bad), Found::Damaged));
    pipeline_store_write(&store, &loose_bad, BLOB_B);
    await_persistence_for(&store, &loose_bad, BLOB_B);
    drop(store);

    let reopened = disk(&scratch.0, A);
    assert!(matches!(read(&reopened, &loose_good), Found::Blob(ref b) if &**b == BLOB_A));
    assert!(matches!(read(&reopened, &packed_new), Found::Blob(ref b) if &**b == b"new packed blob"));
    let repaired = match read(&reopened, &loose_bad) {
        Found::Blob(b) => b,
        _ => panic!("expected repaired loose blob in packfile"),
    };
    assert_eq!(&*repaired, BLOB_B);
    #[cfg(windows)]
    assert!(repaired.is_mapped(), "repaired entry now lives in mmapped packfile");
}

#[test]
fn packfile_rotates_segments_across_threshold_and_maps_closed_segments() {
    let scratch = Scratch::new();
    // 256-byte cap: 16B header + 2 * (32B rec header + 64B payload) = 208B <= 256B;
    // 3rd 64B payload pushes to 304B > 256B -> rotates to pack-0001;
    // 4th oversized 300B payload rotates to pack-0002 and still succeeds.
    let store = Store::new_with_segment_limit(&scratch.0, Scope::NativeWindows(Some(A)), CAP, 256);
    let n1 = pso_named(b"rot-1");
    let n2 = pso_named(b"rot-2");
    let n3 = pso_named(b"rot-3");
    let n4 = pso_named(b"rot-4");
    let b1 = vec![0x11u8; 64];
    let b2 = vec![0x22u8; 64];
    let b3 = vec![0x33u8; 64];
    let b4 = vec![0x44u8; 300];

    for (k, v) in [(&n1, &b1), (&n2, &b2), (&n3, &b3), (&n4, &b4)] {
        pipeline_store_write(&store, k, v);
    }
    await_pending_drain(&store);

    let entries = store.entries.as_deref().unwrap();
    assert!(entries.join("pack-0000.bin").is_file());
    assert!(entries.join("pack-0000.idx").is_file());
    assert!(entries.join("pack-0001.bin").is_file());
    assert!(entries.join("pack-0001.idx").is_file());
    assert!(entries.join("pack-0002.bin").is_file());
    assert!(entries.join("pack-0002.idx").is_file());
    assert!(!entries.join("pack-0003.bin").exists());
    assert!(fs::metadata(entries.join("pack-0000.bin")).unwrap().len() <= 256);
    assert!(fs::metadata(entries.join("pack-0001.bin")).unwrap().len() <= 256);

    // Closed segments (0 and 1) are already mmapped in the writing process on Windows.
    for (k, expected, should_be_mapped) in [
        (&n1, b1.as_slice(), true),
        (&n2, b2.as_slice(), true),
        (&n3, b3.as_slice(), true),
        (&n4, b4.as_slice(), false),
    ] {
        assert!(store.on_disk(k));
        let got = match read(&store, k) {
            Found::Blob(b) => b,
            _ => panic!("missing {k}"),
        };
        assert_eq!(&*got, expected);
        #[cfg(windows)]
        if should_be_mapped {
            assert!(got.is_mapped(), "closed rotated segment for {k} should be mapped");
        }
    }
    drop(store);

    let reopened = Store::new_with_segment_limit(&scratch.0, Scope::NativeWindows(Some(A)), CAP, 256);
    for (k, expected) in [
        (&n1, b1.as_slice()),
        (&n2, b2.as_slice()),
        (&n3, b3.as_slice()),
        (&n4, b4.as_slice()),
    ] {
        assert!(reopened.on_disk(k));
        let got = match read(&reopened, k) {
            Found::Blob(b) => b,
            _ => panic!("missing {k} after reopen"),
        };
        assert_eq!(&*got, expected);
        #[cfg(windows)]
        assert!(got.is_mapped(), "{k} should be mapped after reopen");
    }
}

#[test]
fn on_disk_bytes_and_indexed_check_packfile_and_loose_fallback() {
    let scratch = Scratch::new();
    let packed = pso_named(b"bytes-packed");
    let loose = pso_named(b"bytes-loose");
    let missing = pso_named(b"bytes-missing");

    let initial = disk(&scratch.0, A);
    let entries_dir = initial.entries.clone().unwrap();
    drop(initial);

    write_loose(&entries_dir, &loose, BLOB_A, false);
    let store = disk(&scratch.0, A);
    pipeline_store_write(&store, &packed, BLOB_B);
    await_persistence_for(&store, &packed, BLOB_B);

    let packed_key = pack::hex16(&packed).unwrap();
    let loose_key = pack::hex16(&loose).unwrap();
    let missing_key = pack::hex16(&missing).unwrap();

    // Packfile entry is observed by both full and indexed-only checks.
    assert!(store.on_disk_bytes(&packed_key));
    assert!(store.on_disk_bytes_indexed(&packed_key));

    // Legacy loose entry is observed by `on_disk_bytes`, while `on_disk_bytes_indexed`
    // stays purely in memory so single-threaded startup scanning never stalls on loose stats.
    assert!(store.on_disk_bytes(&loose_key));
    assert!(!store.on_disk_bytes_indexed(&loose_key));

    // Missing entry is false for both.
    assert!(!store.on_disk_bytes(&missing_key));
    assert!(!store.on_disk_bytes_indexed(&missing_key));
}

#[test]
fn compile_gate_bounds_concurrent_cold_compiles() {
    use std::sync::atomic::Ordering::SeqCst;

    let gate = CompileGate::new();
    gate.set_limit(2);
    let active = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let reached_limit = std::sync::Barrier::new(2);

    std::thread::scope(|s| {
        for i in 0..6 {
            let gate = &gate;
            let active = &active;
            let peak = &peak;
            let reached_limit = &reached_limit;
            s.spawn(move || {
                let _permit = gate.acquire();
                let now = active.fetch_add(1, SeqCst) + 1;
                peak.fetch_max(now, SeqCst);
                if i < 2 {
                    reached_limit.wait();
                }
                std::thread::sleep(Duration::from_millis(10));
                active.fetch_sub(1, SeqCst);
            });
        }
    });
    assert_eq!(active.load(SeqCst), 0);
    assert_eq!(peak.load(SeqCst), 2, "concurrent cold compiles must stay within the gate limit");
}

#[test]
fn concurrent_reader_cannot_miss_pending_blob_during_keep_publication() {
    struct Handshake {
        in_keep_after_insert: bool,
        reader_observed: Option<usize>,
    }

    for disk_backed in [true, false] {
        let scratch = Scratch::new();
        let store = if disk_backed {
            disk(&scratch.0, A)
        } else {
            Store::new(&scratch.0, Scope::NativeWindows(None), CAP)
        };
        let gate = Arc::new((
            Mutex::new(Handshake {
                in_keep_after_insert: false,
                reader_observed: None,
            }),
            Condvar::new(),
        ));

        let writer_gate = Arc::clone(&gate);
        *store.keep_after_insert_hook.lock().unwrap() = Some(Arc::new(move || {
            let (lock, cv) = &*writer_gate;
            let mut st = lock.lock().unwrap();
            st.in_keep_after_insert = true;
            cv.notify_all();
            let deadline = Instant::now() + Duration::from_secs(5);
            while st.reader_observed.is_none() {
                let rest = deadline.saturating_duration_since(Instant::now());
                if rest.is_zero() {
                    break;
                }
                let (guard, _) = cv.wait_timeout(st, rest).unwrap();
                st = guard;
            }
            assert!(
                st.reader_observed.is_some(),
                "timed out waiting for concurrent reader to inspect pending_count (disk_backed={disk_backed})"
            );
        }));

        let reader_gate = Arc::clone(&gate);
        *store.read_count_hook.lock().unwrap() = Some(Arc::new(move |count| {
            let (lock, cv) = &*reader_gate;
            let mut st = lock.lock().unwrap();
            st.reader_observed = Some(count);
            cv.notify_all();
        }));

        let found = std::thread::scope(|s| {
            let reader_store = &store;
            let wait_gate = Arc::clone(&gate);
            let reader = s.spawn(move || {
                let (lock, cv) = &*wait_gate;
                let mut st = lock.lock().unwrap();
                while !st.in_keep_after_insert {
                    st = cv.wait(st).unwrap();
                }
                drop(st);
                read(reader_store, PSO)
            });

            keep(&store, PSO, Arc::from(BLOB_A), false);
            reader.join().unwrap()
        });

        *store.keep_after_insert_hook.lock().unwrap() = None;
        *store.read_count_hook.lock().unwrap() = None;

        let observed = gate.0.lock().unwrap().reader_observed;
        assert_eq!(
            observed,
            Some(1),
            "reader must observe positive pending_count before map lock (disk_backed={disk_backed})"
        );
        assert!(
            matches!(found, Found::Blob(ref b) if &**b == BLOB_A),
            "concurrent reader must not miss pending blob (disk_backed={disk_backed})"
        );
        if disk_backed {
            await_persistence(&store, BLOB_A);
        }
    }
}

#[test]
fn requested_worker_compile_bypasses_held_compile_gate_and_urgent_wake_unblocks_waiter() {
    static URGENT: AtomicBool = AtomicBool::new(false);
    URGENT.store(false, Ordering::SeqCst);

    let gate = CompileGate::new();
    gate.set_limit(1);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    std::thread::scope(|s| {
        // Worker 1 holds the single background compile permit.
        let bg_gate = &gate;
        let bg = s.spawn(move || {
            let _permit = bg_gate.acquire();
            held_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Worker 2 pops an already-asked (`REQUESTED`) pipeline and must
        // bypass the held permit immediately without waiting.
        let req_gate = &gate;
        let requested_done = s.spawn(move || {
            with_compile_gate_bypass(true, None, || {
                let permit = req_gate.acquire_unless(compile_gate_bypassed);
                assert!(permit.is_none(), "bypassed acquire must not consume a permit");
            });
        });
        requested_done.join().unwrap();

        // Worker 3 started as a background compile and blocked on the gate;
        // once a draw marks its urgent flag and notifies the gate, it must
        // wake and bypass immediately while Worker 1 still holds the permit.
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let (unblocked_tx, unblocked_rx) = std::sync::mpsc::channel();
        let boosted_gate = &gate;
        let boosted = s.spawn(move || {
            with_compile_gate_bypass(false, Some(&URGENT), || {
                waiting_tx.send(()).unwrap();
                let permit = boosted_gate.acquire_unless(compile_gate_bypassed);
                assert!(permit.is_none(), "urgent waiter must bypass without consuming a permit");
                unblocked_tx.send(()).unwrap();
            });
        });
        waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Wait until Worker 3 is waiting on the gate (cannot finish while urgent==false).
        assert!(unblocked_rx.recv_timeout(Duration::from_millis(20)).is_err());

        URGENT.store(true, Ordering::Release);
        gate.notify_all();
        unblocked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("urgent worker must unblock while background permit is still held");
        boosted.join().unwrap();

        release_tx.send(()).unwrap();
        bg.join().unwrap();
    });
    URGENT.store(false, Ordering::SeqCst);
    assert_eq!(gate.state.lock().unwrap().0, 0, "all permits released");
}

#[test]
fn with_compile_gate_bypass_and_predicate_honor_bypass_now_and_urgent_flag() {
    static URGENT: AtomicBool = AtomicBool::new(false);
    assert!(!compile_gate_bypassed());

    // `bypass_now = true` bypasses immediately without needing the urgent flag.
    with_compile_gate_bypass(true, None, || {
        assert!(compile_gate_bypassed());
    });
    assert!(!compile_gate_bypassed(), "bypass_now must be restored on scope exit");

    // `bypass_now = false` with an urgent flag transitions dynamically when raised.
    URGENT.store(false, Ordering::SeqCst);
    with_compile_gate_bypass(false, Some(&URGENT), || {
        assert!(!compile_gate_bypassed());
        URGENT.store(true, Ordering::SeqCst);
        assert!(compile_gate_bypassed());
    });
    URGENT.store(false, Ordering::SeqCst);
    assert!(!compile_gate_bypassed(), "urgent_flag must be restored on scope exit");
}

#[test]
fn queue_budget_rejects_oversized_and_saturated_writes_and_recovers() {
    let budget = QueueBudget::new(1024);
    assert!(!budget.try_acquire(1025));
    assert_eq!(budget.used(), 0);
    assert!(!budget.try_acquire(4096));
    assert_eq!(budget.used(), 0);
    assert!(budget.try_acquire(1024));
    assert!(!budget.try_acquire(1));
    budget.release(1024);
    assert_eq!(budget.used(), 0);
    assert!(budget.try_acquire(512));
    assert!(budget.try_acquire(512));
    assert!(!budget.try_acquire(1));
    budget.release(512);
    assert!(budget.try_acquire(256));
}

#[test]
fn queue_budget_rejects_single_blob_over_max_queue_bytes_when_empty() {
    let _serial = dropped_serial();
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let budget = Arc::new(QueueBudget::new(MAX_QUEUE_BYTES));
    assert_eq!(budget.used(), 0);
    assert!(budget.has_room());

    assert!(!budget.try_acquire(MAX_QUEUE_BYTES + 1));
    assert_eq!(budget.used(), 0);
    assert!(budget.has_room());
    assert!(BudgetRef::Shared(Arc::clone(&budget)).reserve(MAX_QUEUE_BYTES + 1).is_none());
    assert_eq!(budget.used(), 0);

    let before = COUNTS.dropped.load(Relaxed);
    let oversized = blob(MAX_QUEUE_BYTES + 1);
    assert!(!keep_with_budget(&store, &budget, PSO, oversized, false));
    assert_eq!(COUNTS.dropped.load(Relaxed), before + 1);
    assert_eq!(budget.used(), 0);
    assert!(budget.has_room());
    assert!(store.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(store.pending_count.load(Ordering::Acquire), 0);
    assert!(!store.on_disk(PSO));

    // Exact-limit acquisition still succeeds when the queue is empty.
    assert!(budget.try_acquire(MAX_QUEUE_BYTES));
    assert_eq!(budget.used(), MAX_QUEUE_BYTES);
    assert!(!budget.has_room());
    assert!(!budget.try_acquire(1));
    budget.release(MAX_QUEUE_BYTES);
    assert_eq!(budget.used(), 0);
    assert!(budget.has_room());
}

fn dropped_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn blobs_skip_persistence_without_blocking_when_budget_is_saturated() {
    let _serial = dropped_serial();
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let budget = Arc::new(QueueBudget::new(1024));
    assert!(budget.try_acquire(1024));

    let blob: Arc<[u8]> = Arc::from(BLOB_A);
    assert!(!keep_with_budget(&store, &budget, PSO, blob.clone(), false));
    assert!(!store.on_disk(PSO));
    assert!(store.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(store.pending_count.load(Ordering::Acquire), 0);
    assert_eq!(budget.used(), 1024);

    // Process-only stores without a disk scope still retain blobs in memory.
    let mem_only = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(keep_with_budget(&mem_only, &budget, PSO, blob, false));
    assert!(mem_only.pending.lock().unwrap_or_else(|e| e.into_inner()).contains_key(PSO));
    assert_eq!(mem_only.pending_count.load(Ordering::Acquire), 1);
    budget.release(1024);
    assert_eq!(budget.used(), 0);
}

#[test]
fn writer_releases_injected_budget_on_success_failure_and_shutdown() {
    let scratch = Scratch::new();
    let blob: Arc<[u8]> = Arc::from(BLOB_A);

    // 1. End-to-end successful write through the background writer releases the injected budget.
    let store = disk(&scratch.0, A);
    let budget = Arc::new(QueueBudget::new(1024));
    assert!(keep_with_budget(&store, &budget, PSO, blob.clone(), false));
    await_persistence(&store, BLOB_A);
    let began = Instant::now();
    while budget.used() != 0 {
        assert!(began.elapsed() < HANG_GUARD, "writer did not release injected budget");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(store.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(store.pending_count.load(Ordering::Acquire), 0);

    // 2. Missing writer (sender == None) and disconnected receiver both release both
    //    `pending` and the reservation immediately without leaking budget.
    let send_fail_store = disk(&scratch.0, WindowsIdentity { driver: 20, ..A });
    assert!(!keep_with_sender(&send_fail_store, BudgetRef::Shared(Arc::clone(&budget)), None, PSO, blob.clone(), false));
    assert_eq!(budget.used(), 0);
    assert!(send_fail_store.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(send_fail_store.pending_count.load(Ordering::Acquire), 0);

    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    drop(rx);
    let tx = Mutex::new(tx);
    assert!(!keep_with_sender(
        &send_fail_store,
        BudgetRef::Shared(Arc::clone(&budget)),
        Some(&tx),
        PSO,
        blob.clone(),
        false,
    ));
    assert_eq!(budget.used(), 0);
    assert!(send_fail_store.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(send_fail_store.pending_count.load(Ordering::Acquire), 0);

    // 3. Writer I/O failure (entries dir points to a regular file) still calls `forget`
    //    and returns used bytes and `pending` back to empty/0.
    let blocking_file = scratch.0.join("not-a-directory");
    fs::write(&blocking_file, b"occupies path").unwrap();
    let mut bad_store = disk(&scratch.0, WindowsIdentity { driver: 30, ..A });
    bad_store.entries = Some(blocking_file.clone());
    bad_store.pack = Some(Arc::new(pack::PackStore::open(blocking_file, pack::SEGMENT_MAX_BYTES)));
    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    let tx = Mutex::new(tx);
    assert!(keep_with_sender(
        &bad_store,
        BudgetRef::Shared(Arc::clone(&budget)),
        Some(&tx),
        PSO,
        blob.clone(),
        false,
    ));
    assert_eq!(budget.used(), blob.len());
    run_job(rx.recv().unwrap());
    assert_eq!(budget.used(), 0);
    assert!(bad_store.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(bad_store.pending_count.load(Ordering::Acquire), 0);

    // 4. Receiver shutdown before draining queued jobs drops `Reservation` tokens
    //    and returns used bytes to 0.
    assert!(keep_with_sender(
        &send_fail_store,
        BudgetRef::Shared(Arc::clone(&budget)),
        Some(&tx),
        PSO,
        blob.clone(),
        false,
    ));
    assert_eq!(budget.used(), blob.len());
    drop(rx);
    assert_eq!(budget.used(), 0);
}

#[test]
fn budget_has_room_tracks_limit_and_recovery() {
    assert_eq!(WRITER_BUDGET.limit, 64 << 20);
    assert!(budget_has_room());

    let budget = QueueBudget::new(1024);
    assert!(budget.has_room());
    assert!(budget.try_acquire(512));
    assert!(budget.has_room());
    assert!(budget.try_acquire(512));
    assert!(!budget.has_room());
    budget.release(512);
    assert!(budget.has_room());
    budget.release(512);
    assert!(budget.has_room());

    // Rejecting an oversized blob on an empty queue leaves `has_room` intact.
    assert!(!budget.try_acquire(4096));
    assert_eq!(budget.used(), 0);
    assert!(budget.has_room());
}

#[test]
fn dropped_counter_increments_on_saturation_and_appears_in_counts_log() {
    let _serial = dropped_serial();
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let budget = Arc::new(QueueBudget::new(1024));
    let blob: Arc<[u8]> = Arc::from(BLOB_A);
    let before = COUNTS.dropped.load(Relaxed);

    assert!(budget.try_acquire(1024));
    assert!(!budget.has_room());
    assert!(!keep_with_budget(&store, &budget, PSO, blob.clone(), false));
    assert_eq!(COUNTS.dropped.load(Relaxed), before + 1);
    assert!(!keep_with_budget(&store, &budget, PSO, blob.clone(), false));
    assert_eq!(COUNTS.dropped.load(Relaxed), before + 2);

    // Memory-only stores and non-budget send failures do not count as budget drops.
    let mem_only = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(keep_with_budget(&mem_only, &budget, PSO, blob.clone(), false));
    assert_eq!(COUNTS.dropped.load(Relaxed), before + 2);

    budget.release(1024);
    assert!(budget.has_room());
    assert!(!keep_with_sender(
        &store,
        BudgetRef::Shared(Arc::clone(&budget)),
        None,
        PSO,
        blob.clone(),
        false,
    ));
    assert_eq!(COUNTS.dropped.load(Relaxed), before + 2);

    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    drop(rx);
    let tx = Mutex::new(tx);
    assert!(!keep_with_sender(
        &store,
        BudgetRef::Shared(Arc::clone(&budget)),
        Some(&tx),
        PSO,
        blob,
        false,
    ));
    assert_eq!(COUNTS.dropped.load(Relaxed), before + 2);

    struct DroppedField(Option<u64>);
    impl tracing::field::Visit for DroppedField {
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            if field.name() == "dropped" {
                self.0 = Some(value);
            }
        }

        fn record_debug(
            &mut self,
            _field: &tracing::field::Field,
            _value: &dyn std::fmt::Debug,
        ) {
        }
    }

    struct Capture(Arc<Mutex<Option<u64>>>);
    impl tracing::Subscriber for Capture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::DEBUG
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = DroppedField(None);
            event.record(&mut visitor);
            if let Some(dropped) = visitor.0 {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(dropped);
            }
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    let logged = Arc::new(Mutex::new(None));
    tracing::subscriber::with_default(Capture(Arc::clone(&logged)), || say("saturation test"));
    assert_eq!(*logged.lock().unwrap_or_else(|e| e.into_inner()), Some(before + 2));
}
